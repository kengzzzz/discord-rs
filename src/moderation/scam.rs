use std::{
    collections::{HashMap, HashSet, VecDeque},
    hash::{BuildHasher as _, RandomState},
    sync::{Arc, Mutex},
    time::Instant,
};

use anyhow::Context as _;
use futures::StreamExt as _;
use tokio::sync::mpsc;
use twilight_model::{
    channel::{Attachment, Message},
    guild::Permissions,
    id::{
        Id,
        marker::{GuildMarker, MessageMarker, UserMarker},
    },
};

use super::{
    excerpt,
    quarantine::{self, Evidence},
    scoring::{self, Action},
};
use crate::{
    app::App,
    config::ScamConfig,
    db::quarantine::Reason,
    discord::errors,
    features::relay,
    image_worker::{ImageWorker, WorkerError},
};

struct Job {
    app: Arc<App>,
    message: Message,
    enqueued: Instant,
    /// From an update: it holds only the new media and never relays.
    edited: bool,
}

/// What a scan reads: an upload, or a link preview's image through Discord's proxy.
#[derive(Clone, Copy)]
enum Media<'a> {
    File(&'a Attachment),
    Preview(crate::discord::Preview<'a>),
}

impl std::fmt::Display for Media<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Media::File(attachment) => write!(f, "{}", attachment.id),
            Media::Preview(_) => f.write_str("link preview"),
        }
    }
}

/// Every candidate; a job scans at most `max_images_per_message` of them.
fn media(message: &Message) -> Vec<Media<'_>> {
    let mut items: Vec<Media<'_>> = eligible(crate::discord::shown_attachments(message))
        .into_iter()
        .map(Media::File)
        .collect();
    for preview in crate::discord::preview_images(message) {
        if !items
            .iter()
            .any(|item| matches!(item, Media::Preview(seen) if seen.url == preview.url))
        {
            items.push(Media::Preview(preview));
        }
    }
    items
}

/// Media scanned lately, so repeated edits and Discord's preview updates aren't scanned again.
/// Forgetting one only costs a rescan.
const SEEN: usize = 8192;

#[derive(Default)]
struct Seen {
    keys: HashSet<u64>,
    order: VecDeque<u64>,
}

impl Seen {
    fn insert(&mut self, key: u64) -> bool {
        if !self.keys.insert(key) {
            return false;
        }
        self.order.push_back(key);
        if self.order.len() > SEEN
            && let Some(oldest) = self.order.pop_front()
        {
            self.keys.remove(&oldest);
        }
        true
    }

    fn remove(&mut self, key: u64) {
        if self.keys.remove(&key)
            && let Some(at) = self
                .order
                .iter()
                .position(|k| *k == key)
        {
            self.order.remove(at);
        }
    }
}

/// So one member can't fill the shared queue; the rest wait in their own line.
const MAX_QUEUED_PER_MEMBER: usize = 3;
/// Past this the member floods faster than scans run, so the message is deleted.
const MAX_WAITING_PER_MEMBER: usize = 20;
/// All lines together. Past it the longest line's newest message is deleted like a flood.
const MAX_WAITING: usize = 128;

type Member = (Id<GuildMarker>, Id<UserMarker>);

pub(super) const STAFF: Permissions = Permissions::ADMINISTRATOR
    .union(Permissions::MANAGE_MESSAGES)
    .union(Permissions::MODERATE_MEMBERS);

#[derive(Default)]
struct Pending {
    queued: usize,
    waiting: VecDeque<Job>,
}

#[derive(Default)]
struct Lines {
    members: HashMap<Member, Pending>,
    waiting: usize,
}

pub struct ScamQueue {
    tx: Option<mpsc::Sender<Job>>,
    rx: Mutex<Option<mpsc::Receiver<Job>>>,
    config: ScamConfig,
    pending: Mutex<Lines>,
    seen: Mutex<Seen>,
    hasher: RandomState,
    web: reqwest::Client,
}

impl ScamQueue {
    pub fn new(config: &ScamConfig) -> anyhow::Result<Self> {
        let (tx, rx) = if config.enabled {
            let (tx, rx) = mpsc::channel(config.queue_capacity);
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        Ok(Self {
            tx,
            rx: Mutex::new(rx),
            config: config.clone(),
            pending: Mutex::default(),
            seen: Mutex::default(),
            hasher: RandomState::new(),
            web: reqwest::Client::builder()
                .user_agent(crate::app::USER_AGENT)
                .connect_timeout(std::time::Duration::from_secs(10))
                // A link preview's proxy URL names a site the poster picked; never follow a hop
                // off Discord to it or to something on our network.
                .redirect(reqwest::redirect::Policy::custom(|attempt| {
                    if attempt.previous().len() > 5
                        || !crate::discord::discord_media(attempt.url().as_str())
                    {
                        attempt.error("redirect away from Discord's media")
                    } else {
                        attempt.follow()
                    }
                }))
                .build()?,
        })
    }

    pub fn enabled(&self) -> bool {
        self.tx.is_some()
    }

    pub fn should_scan(&self, app: &App, guild: Id<GuildMarker>, message: &Message) -> bool {
        self.enabled() && app.guild(guild).scam_detect && !media(message).is_empty()
    }

    /// Only looks; `unseen` takes them.
    pub fn has_unseen(&self, message: &Message) -> bool {
        let seen = self.seen();
        media(message).into_iter().any(|item| {
            !seen
                .keys
                .contains(&self.key(message.id, item))
        })
    }

    /// The update cut down to media not scanned yet, now marked as scanned; None if there is none.
    pub fn unseen(&self, mut message: Message) -> Option<Message> {
        let mut files = Vec::new();
        let mut previews = Vec::new();
        {
            let mut seen = self.seen();
            for item in media(&message) {
                if files.len() + previews.len() == self.config.max_images_per_message {
                    break;
                }
                if seen.insert(self.key(message.id, item)) {
                    match item {
                        Media::File(attachment) => files.push(attachment.id),
                        Media::Preview(p) => previews.push(crate::discord::preview_embed(
                            p.url.to_owned(),
                            p.width,
                            p.height,
                        )),
                    }
                }
            }
        }
        if files.is_empty() && previews.is_empty() {
            return None;
        }
        // The scan reads what the copy shows.
        let mut attachments = std::mem::take(&mut message.attachments);
        if attachments.is_empty()
            && let Some(snapshot) = message.message_snapshots.first_mut()
        {
            attachments = std::mem::take(&mut snapshot.message.attachments);
        }
        attachments.retain(|a| files.contains(&a.id));
        message.attachments = attachments;
        message.embeds = previews;
        message.message_snapshots = Vec::new();
        message.referenced_message = None;
        Some(message)
    }

    /// Media past one job's cap get jobs of their own, since no update may follow to bring them.
    pub fn enqueue_unseen(&self, app: &Arc<App>, message: &Message) {
        // All taken before any is queued: a full queue forgets what it drops.
        let jobs: Vec<Message> =
            std::iter::from_fn(|| self.unseen(crate::discord::without_reply(message))).collect();
        for job in jobs {
            self.enqueue(Arc::clone(app), job, true);
        }
    }

    fn remember(&self, message: &Message) {
        let mut seen = self.seen();
        for item in media(message)
            .into_iter()
            .take(self.config.max_images_per_message)
        {
            seen.insert(self.key(message.id, item));
        }
    }

    /// So an update can bring back media whose scan was dropped.
    fn forget(&self, message: &Message) {
        let mut seen = self.seen();
        for item in media(message)
            .into_iter()
            .take(self.config.max_images_per_message)
        {
            seen.remove(self.key(message.id, item));
        }
    }

    fn key(&self, message: Id<MessageMarker>, item: Media<'_>) -> u64 {
        match item {
            Media::File(attachment) => self
                .hasher
                .hash_one((message, 0u8, attachment.id)),
            Media::Preview(preview) => self
                .hasher
                .hash_one((message, 1u8, preview.url)),
        }
    }

    fn seen(&self) -> std::sync::MutexGuard<'_, Seen> {
        self.seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn enqueue(&self, app: Arc<App>, message: Message, edited: bool) {
        if self.tx.is_none() {
            return;
        }
        let Some(guild) = message.guild_id else {
            return;
        };
        if !edited {
            self.remember(&message);
        }
        let key = (guild, message.author.id);
        let job = Job { app, message, enqueued: Instant::now(), edited };
        let (job, flooded) = {
            let mut pending = self
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let lines = &mut *pending;
            let entry = lines.members.entry(key).or_default();
            if entry.queued < MAX_QUEUED_PER_MEMBER {
                entry.queued += 1;
                (Some(job), None)
            } else if entry.waiting.len() >= MAX_WAITING_PER_MEMBER {
                (None, Some(job))
            } else if lines.waiting < MAX_WAITING {
                entry.waiting.push_back(job);
                lines.waiting += 1;
                (None, None)
            } else {
                // The longest line pays (oldest first among equals), so alts filling the lines
                // can't get other members' messages deleted.
                let own = entry.waiting.len();
                let evicted = lines
                    .members
                    .values_mut()
                    .max_by_key(|p| {
                        (
                            p.waiting.len(),
                            p.waiting
                                .front()
                                .map(|job| std::cmp::Reverse(job.enqueued)),
                        )
                    })
                    .filter(|p| p.waiting.len() > own)
                    .and_then(|p| p.waiting.pop_back());
                match evicted {
                    Some(evicted) => {
                        lines
                            .members
                            .entry(key)
                            .or_default()
                            .waiting
                            .push_back(job);
                        (None, Some(evicted))
                    }
                    None => (None, Some(job)),
                }
            }
        };
        if let Some(flooded) = flooded {
            metrics::counter!("scam_scans_total", "result" => "flood").increment(1);
            let deleting = delete_later(&flooded.app, &flooded.message, "scam_flood");
            if !deleting {
                self.forget(&flooded.message);
            }
            tracing::warn!(
                guild = flooded
                    .message
                    .guild_id
                    .map_or(0, Id::get),
                user = flooded.message.author.id.get(),
                deleting,
                "too many images waiting for a scan"
            );
        }
        if let Some(job) = job {
            self.send(key, job);
        }
    }

    fn send(&self, key: Member, mut job: Job) {
        let Some(tx) = &self.tx else {
            return;
        };
        loop {
            let job_back = match tx.try_send(job) {
                Ok(()) => return,
                Err(
                    mpsc::error::TrySendError::Full(job) | mpsc::error::TrySendError::Closed(job),
                ) => job,
            };
            metrics::counter!("scam_scans_total", "result" => "dropped").increment(1);
            self.forget(&job_back.message);
            if job_back.edited {
                tracing::warn!("scam scan queue full; an edit's new images go unscanned");
            } else {
                tracing::warn!("scam scan queue full; relaying without a scan");
                relay_later(&job_back.app, job_back.message);
            }
            match self.finish(key) {
                Some(next) => job = next,
                None => return,
            }
        }
    }

    fn finish(&self, key: Member) -> Option<Job> {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = pending.members.get_mut(&key)?;
        if let Some(next) = entry.waiting.pop_front() {
            pending.waiting -= 1;
            return Some(next);
        }
        entry.queued = entry.queued.saturating_sub(1);
        if entry.queued == 0 {
            pending.members.remove(&key);
        }
        None
    }

    fn done(&self, key: Member) {
        if let Some(next) = self.finish(key) {
            self.send(key, next);
        }
    }
}

fn delete_later(app: &Arc<App>, message: &Message, kind: &'static str) -> bool {
    let (app2, channel, id) = (Arc::clone(app), message.channel_id, message.id);
    app.spawn_cleanup(kind, async move {
        if let Err(error) = app2
            .http
            .delete_message(channel, id)
            .await
            && !errors::is(&error, errors::UNKNOWN_MESSAGE)
        {
            tracing::warn!(%error, "failed to delete image message");
        }
    })
}

async fn has_case(app: &App, message: &Message) -> bool {
    case_exists(app, message.guild_id, message.author.id).await
}

async fn case_exists(app: &App, guild: Option<Id<GuildMarker>>, user: Id<UserMarker>) -> bool {
    let Some(guild) = guild else { return false };
    matches!(
        app.db
            .call(move |c| crate::db::quarantine::get(c, guild, user))
            .await,
        Ok(Some(_))
    )
}

async fn sender_quarantined(app: &Arc<App>, message: &Message) -> bool {
    let quarantined = has_case(app, message).await;
    if quarantined {
        metrics::counter!("scam_scans_total", "result" => "quarantined").increment(1);
        delete_later(app, message, "scam_quarantined");
    }
    quarantined
}

/// Every path that lets a held message out comes here, so a sender quarantined meanwhile is caught.
fn relay_later(app: &Arc<App>, message: Message) {
    let (guild, user, channel, id) = (
        message.guild_id,
        message.author.id,
        message.channel_id,
        message.id,
    );
    let relays = guild.is_some_and(|guild| !relay::relay_kinds(app, guild, channel).is_empty());
    let app2 = Arc::clone(app);
    let relayed = relays
        && app.spawn_relay(async move {
            if has_case(&app2, &message).await {
                metrics::counter!("scam_scans_total", "result" => "quarantined").increment(1);
                if let Err(error) = app2
                    .http
                    .delete_message(message.channel_id, message.id)
                    .await
                    && !errors::is(&error, errors::UNKNOWN_MESSAGE)
                {
                    tracing::warn!(%error, "failed to delete image message");
                }
                return;
            }
            relay::on_message(&app2, message).await;
        });
    // Not relayed, but a sender quarantined meanwhile still loses the message.
    if !relayed {
        let app2 = Arc::clone(app);
        app.spawn_cleanup("scam_quarantined", async move {
            if case_exists(&app2, guild, user).await {
                metrics::counter!("scam_scans_total", "result" => "quarantined").increment(1);
                if let Err(error) = app2
                    .http
                    .delete_message(channel, id)
                    .await
                    && !errors::is(&error, errors::UNKNOWN_MESSAGE)
                {
                    tracing::warn!(%error, "failed to delete image message");
                }
            }
        });
    }
}

/// Any size: one too large to download, or AVIF, which we can't decode, is read as Discord's copy.
pub fn eligible(attachments: &[Attachment]) -> Vec<&Attachment> {
    attachments
        .iter()
        .filter(|a| {
            a.content_type
                .as_deref()
                .is_some_and(|t| {
                    matches!(
                        t,
                        "image/png"
                            | "image/apng"
                            | "image/jpeg"
                            | "image/webp"
                            | "image/gif"
                            | "image/bmp"
                            | "image/avif"
                    )
                })
        })
        .collect()
}

pub fn start(app: &Arc<App>) {
    let Some(mut rx) = app
        .moderation
        .scam
        .rx
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
    else {
        return;
    };
    let app2 = Arc::clone(app);
    app.spawn(async move {
        // Not fatal: each scan retries in a fresh worker, and failures are counted.
        if let Err(error) = app2.images.load().await {
            tracing::error!(%error, "OCR engine failed to load; each scan will retry");
        }
        let engine = Some(&app2.images);
        loop {
            let job = tokio::select! {
                () = app2.shutdown.cancelled() => break,
                job = rx.recv() => job,
            };
            let Some(job) = job else { break };
            let key = job
                .message
                .guild_id
                .map(|guild| (guild, job.message.author.id));
            // This task owns the queue; if it died, every later image would go out unscanned.
            if futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(process(job, engine)))
                .await
                .is_err()
                && let Some(key) = key
            {
                app2.moderation.scam.done(key);
            }
        }
    });
}

async fn process(job: Job, engine: Option<&ImageWorker>) {
    let Job { app, message, enqueued, edited } = job;
    let Some(guild) = message.guild_id else { return };
    let key = (guild, message.author.id);
    scan_message(&app, guild, message, enqueued, edited, engine).await;
    app.moderation.scam.done(key);
}

async fn scan_message(
    app: &Arc<App>,
    guild: Id<GuildMarker>,
    message: Message,
    enqueued: Instant,
    edited: bool,
    engine: Option<&ImageWorker>,
) {
    let config = &app.config.scam;
    if sender_quarantined(app, &message).await {
        return;
    }
    let Some(engine) = engine else {
        metrics::counter!("scam_scans_total", "result" => "skipped").increment(1);
        if !edited {
            relay_later(app, message);
        }
        return;
    };
    // Past the hold the copy goes out unscanned, but a late block still deletes and quarantines.
    // An edit never relays: its post was relayed or held when it was created.
    let mut relayed = edited;
    if !relayed && enqueued.elapsed() >= config.job_ttl {
        metrics::counter!("scam_scans_total", "result" => "late").increment(1);
        relay_later(app, message.clone());
        relayed = true;
    }

    for item in media(&message)
        .into_iter()
        .take(config.max_images_per_message)
    {
        let started = Instant::now();
        let scan = tokio::time::timeout(scan_limit(config), scan(app, engine, item)).await;
        metrics::histogram!("scam_scan_seconds").record(started.elapsed().as_secs_f64());
        let (text, score) = match scan {
            Ok(Ok((text, score, partial))) => {
                // Scored on what was read; a steady count means OCR is too slow for the timeout.
                if partial {
                    metrics::counter!("scam_scans_partial_total").increment(1);
                    tracing::warn!(media = %item, "scam scan stopped at its deadline");
                }
                (text, score)
            }
            // Unreadable even as Discord's copy: relay unscanned.
            Ok(Err(error)) => {
                let result = match error.downcast_ref::<WorkerError>() {
                    Some(WorkerError::Crashed(_)) => "crashed",
                    Some(WorkerError::Late) => "timeout",
                    _ => "error",
                };
                metrics::counter!("scam_scans_total", "result" => result).increment(1);
                tracing::warn!(
                    guild = guild.get(),
                    channel = message.channel_id.get(),
                    message_id = message.id.get(),
                    media = %item,
                    user = message.author.id.get(),
                    error = %format_args!("{error:#}"),
                    "scam scan failed"
                );
                continue;
            }
            Err(_) => {
                metrics::counter!("scam_scans_total", "result" => "timeout").increment(1);
                tracing::warn!(
                    guild = guild.get(),
                    channel = message.channel_id.get(),
                    message_id = message.id.get(),
                    media = %item,
                    "scam scan timed out"
                );
                continue;
            }
        };
        let label = match score.action {
            Action::Allow => "allow",
            Action::Review => "review",
            Action::Block => "block",
        };
        metrics::counter!("scam_scans_total", "result" => label).increment(1);
        if score.action == Action::Block {
            tracing::warn!(
                guild = guild.get(),
                channel = message.channel_id.get(),
                message_id = message.id.get(),
                media = %item,
                edited,
                user = message.author.id.get(),
                risk = score.risk,
                reasons = ?score.reasons,
                "scam image detected"
            );
            block(app, guild, &message, &text, &score).await;
            return;
        }
        // One line per image, so "scanned and allowed" can be told from "never scanned".
        tracing::info!(
            guild = guild.get(),
            channel = message.channel_id.get(),
            message_id = message.id.get(),
            media = %item,
            edited,
            user = message.author.id.get(),
            risk = score.risk,
            result = label,
            reasons = ?score.reasons,
            "image scanned"
        );
    }
    if !relayed {
        relay_later(app, message);
    }
}

/// Discord's copy is asked for at about the size we read, so an image too large or slow for us
/// comes back readable.
const COPY_PIXELS: u64 = 3_500_000;

fn discord_copy(item: Media<'_>, animated: bool) -> Option<String> {
    let (url, width, height) = match item {
        Media::File(file) => (file.proxy_url.as_str(), file.width, file.height),
        Media::Preview(preview) => (preview.url, preview.width, preview.height),
    };
    let mut copy = reqwest::Url::parse(url).ok()?;
    // Discord obeys the first of two, and a link can carry the poster's own.
    let kept: Vec<_> = copy
        .query_pairs()
        .into_owned()
        .filter(|(name, _)| {
            !matches!(
                name.as_str(),
                "format" | "animated" | "width" | "height" | "quality"
            )
        })
        .collect();
    let mut query = copy.query_pairs_mut();
    query
        .clear()
        .extend_pairs(kept)
        .append_pair("format", "webp");
    if animated {
        query.append_pair("animated", "true");
    }
    if let (Some(width), Some(height)) = (width, height)
        && width.saturating_mul(height) > COPY_PIXELS
    {
        let scale = (COPY_PIXELS as f64 / (width as f64 * height as f64)).sqrt();
        let side = |length: u64| {
            ((length as f64 * scale) as u64)
                .max(1)
                .to_string()
        };
        query
            .append_pair("width", &side(width))
            .append_pair("height", &side(height));
    }
    drop(query);
    Some(copy.into())
}

/// A backstop only; each step has its own limit.
fn scan_limit(config: &ScamConfig) -> std::time::Duration {
    config.scan_timeout * 2 + config.download_timeout * 3
}

async fn scan(
    app: &App,
    engine: &ImageWorker,
    item: Media<'_>,
) -> anyhow::Result<(String, scoring::Score, bool)> {
    let config = &app.config.scam;
    // Discord's media proxy transcodes files our decoders refuse (e.g. arithmetic-coded JPEG),
    // and it is another host when a CDN download stalls, so scan the copy members see. Without
    // `animated` it is only the first frame, which can be a decoy.
    let sources = match item {
        Media::File(file) => [
            (file.size <= config.max_upload_bytes
                && file.content_type.as_deref() != Some("image/avif"))
            .then(|| (file.url.clone(), file.size, false)),
            discord_copy(item, true).map(|url| (url, 0, false)),
            discord_copy(item, false).map(|url| (url, 0, true)),
        ],
        // Already Discord's copy.
        Media::Preview(preview) => [
            discord_copy(item, true).map(|url| (url, 0, false)),
            discord_copy(item, false).map(|url| (url, 0, true)),
            Some((preview.url.to_owned(), 0, true)),
        ],
    };
    // Counts only while the worker is this scan's; all reads share it.
    let mut budget = config.scan_timeout * 4 / 5;
    let mut failed: Option<anyhow::Error> = None;
    for (url, size, still) in sources.into_iter().flatten() {
        if budget.is_zero() {
            break;
        }
        let error = match download(app, &url, size, config).await {
            Ok(bytes) => match engine.ocr(&bytes, &mut budget).await {
                Ok((text, partial)) => {
                    if still && let Some(failed) = failed {
                        tracing::warn!(error = %format_args!("{failed:#}"), media = %item, "only a still copy could be read");
                    }
                    return Ok(scored(text, partial, config));
                }
                Err(error @ (WorkerError::Refused(_) | WorkerError::Crashed(_))) => error.into(),
                Err(error) => return Err(error.into()),
            },
            Err(error) => error,
        };
        failed = Some(match failed {
            Some(before) => error.context(format!("{before:#}; Discord's copy")),
            None => error,
        });
    }
    Err(failed.unwrap_or_else(|| anyhow::anyhow!("no address to scan")))
}

fn scored(text: String, partial: bool, config: &ScamConfig) -> (String, scoring::Score, bool) {
    let score = scoring::score_text(
        &text,
        config.block_threshold,
        config.review_threshold,
    );
    (text, score, partial)
}

async fn download(
    app: &App,
    url: &str,
    size_hint: u64,
    config: &ScamConfig,
) -> anyhow::Result<Vec<u8>> {
    let response = app
        .moderation
        .scam
        .web
        .get(url)
        .timeout(config.download_timeout)
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .context("image download failed")?
        .error_for_status()
        .map_err(reqwest::Error::without_url)?;
    let mut body = Vec::with_capacity(size_hint.min(config.max_upload_bytes) as usize);
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(reqwest::Error::without_url)?;
        if (body.len() + chunk.len()) as u64 > config.max_upload_bytes {
            anyhow::bail!("image exceeds size limit");
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

async fn block(
    app: &Arc<App>,
    guild: Id<GuildMarker>,
    message: &Message,
    text: &str,
    score: &scoring::Score,
) {
    // Before the delete: its MessageDelete would otherwise take the copies at normal priority.
    relay::delete_copies(app, &[message.id], true);
    if let Err(error) = app
        .http
        .delete_message(message.channel_id, message.id)
        .await
        && !errors::is(&error, errors::UNKNOWN_MESSAGE)
    {
        tracing::warn!(%error, "failed to delete scam message");
    }
    // Staff post scam images to report them, so deleting is enough.
    let roles = message
        .member
        .as_ref()
        .map_or(&[][..], |m| m.roles.as_slice());
    if super::holds_any(app, guild, message.author.id, roles, STAFF) {
        metrics::counter!("scam_scans_total", "result" => "staff").increment(1);
        tracing::warn!(
            guild = guild.get(),
            user = message.author.id.get(),
            "scam image from staff deleted without a quarantine"
        );
        return;
    }
    let mut evidence_text = excerpt(message);
    let ocr = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let ocr = crate::discord::ui::truncate(&ocr, 300);
    if !ocr.is_empty() {
        evidence_text.push_str(&format!("\nOCR: {ocr}"));
    }
    let evidence = Evidence {
        summary: format!(
            "risk {:.2} · {}",
            score.risk,
            score.reasons.join(", ")
        ),
        excerpt: evidence_text,
        channel: Some(message.channel_id),
    };
    match quarantine::quarantine(
        app,
        guild,
        &message.author,
        Reason::Scam,
        evidence,
        None,
    )
    .await
    {
        Ok(quarantine::QuarantineOutcome::NotConfigured) => {
            tracing::warn!(
                guild = guild.get(),
                "scam sender not quarantined: quarantine is not set up"
            );
        }
        Ok(_) => {}
        Err(error) => tracing::error!(%error, "failed to quarantine scam sender"),
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    use super::*;

    #[test]
    fn seen_forgets_the_oldest_past_its_cap() {
        let mut seen = Seen::default();
        for key in 0..=SEEN as u64 {
            assert!(seen.insert(key));
        }
        assert!(!seen.insert(SEEN as u64));
        assert!(seen.insert(0));
        assert_eq!(seen.keys.len(), SEEN);
        assert_eq!(seen.order.len(), SEEN);
    }

    #[test]
    fn a_forgotten_key_added_again_stays() {
        let mut seen = Seen::default();
        for key in 0..SEEN as u64 {
            seen.insert(key);
        }
        seen.remove(0);
        assert!(seen.insert(0));
        assert!(seen.keys.contains(&0));
        assert_eq!(seen.keys.len(), seen.order.len());
    }

    #[tokio::test]
    async fn media_past_the_cap_is_scanned_in_jobs_of_its_own() {
        let app = crate::app::test_app().await;
        let queue = ScamQueue::new(&ScamConfig {
            enabled: true,
            max_images_per_message: 1,
            ..app.config.scam.clone()
        })
        .unwrap();
        let message: Message = serde_json::from_value(serde_json::json!({
            "id": "1000", "channel_id": "20", "guild_id": "30",
            "author": {"id": "7", "username": "a", "discriminator": "0", "avatar": null},
            "content": "", "timestamp": "2026-11-08T00:00:00+00:00", "edited_timestamp": null,
            "tts": false, "mention_everyone": false, "mentions": [], "mention_roles": [],
            "attachments": [], "pinned": false, "type": 0,
            "embeds": (["a", "b", "c"].map(|name| serde_json::json!({"type": "", "thumbnail": {
                "url": "", "proxy_url": format!("https://images-ext-1.discordapp.net/external/{name}")}})))
        }))
        .unwrap();
        queue.enqueue(Arc::clone(&app), message.clone(), false);
        queue.enqueue_unseen(&app, &message);
        let mut rx = queue.rx.lock().unwrap().take().unwrap();
        for (name, edited) in [("a", false), ("b", true), ("c", true)] {
            let job = rx.try_recv().unwrap();
            assert_eq!(job.edited, edited);
            assert_eq!(
                crate::discord::preview_images(&job.message)
                    .map(|p| p.url)
                    .take(1)
                    .collect::<Vec<_>>(),
                [format!("https://images-ext-1.discordapp.net/external/{name}")]
            );
        }
        assert!(rx.try_recv().is_err());
        assert!(queue.unseen(message).is_none());
    }

    #[test]
    fn large_and_avif_files_are_scanned() {
        let file = |size: u64, kind: &str| -> Attachment {
            serde_json::from_value(serde_json::json!({
                "id": "1", "filename": "a", "size": size, "content_type": kind,
                "url": "https://cdn.discordapp.com/a", "proxy_url": "https://media.discordapp.net/a"
            }))
            .unwrap()
        };
        let files = [file(19 << 20, "image/png"), file(1, "image/avif"), file(1, "text/plain")];
        assert_eq!(eligible(&files), [&files[0], &files[1]]);
    }

    #[tokio::test]
    async fn an_update_scans_only_media_not_seen_yet() {
        let app = crate::app::test_app().await;
        let queue =
            ScamQueue::new(&ScamConfig { enabled: true, ..app.config.scam.clone() }).unwrap();
        let file = |id: &str| {
            serde_json::json!({
                "id": id, "filename": "a.png", "size": 10,
                "url": format!("https://cdn.discordapp.com/{id}.png"),
                "proxy_url": format!("https://media.discordapp.net/{id}.png"),
                "content_type": "image/png"
            })
        };
        let preview = |name: &str| {
            serde_json::json!({"type": "", "thumbnail": {"url": "",
                "proxy_url": format!("https://images-ext-1.discordapp.net/external/{name}")}})
        };
        let message = |attachments: Vec<serde_json::Value>, embeds: Vec<serde_json::Value>| {
            serde_json::from_value::<Message>(serde_json::json!({
                "id": "1000", "channel_id": "20", "guild_id": "30",
                "author": {"id": "7", "username": "a", "discriminator": "0", "avatar": null},
                "content": "", "timestamp": "2026-11-08T00:00:00+00:00", "edited_timestamp": null,
                "tts": false, "mention_everyone": false, "mentions": [], "mention_roles": [],
                "attachments": attachments, "embeds": embeds, "pinned": false, "type": 0
            }))
            .unwrap()
        };
        // The post's file was scanned when it was created.
        queue.enqueue(
            Arc::clone(&app),
            message(vec![file("1")], vec![]),
            false,
        );
        // Discord's preview update sends the file again; only the preview is new.
        let update = message(vec![file("1")], vec![preview("p")]);
        assert!(queue.has_unseen(&update));
        let fresh = queue.unseen(update.clone()).unwrap();
        assert!(fresh.attachments.is_empty());
        assert_eq!(
            crate::discord::preview_images(&fresh)
                .map(|p| p.url)
                .collect::<Vec<_>>(),
            ["https://images-ext-1.discordapp.net/external/p"]
        );
        assert!(!queue.has_unseen(&update));
        assert!(queue.unseen(update).is_none());
        // A file added by an edit is new.
        let fresh = queue
            .unseen(message(
                vec![file("1"), file("2")],
                vec![preview("p")],
            ))
            .unwrap();
        assert_eq!(
            fresh
                .attachments
                .iter()
                .map(|a| a.id.get())
                .collect::<Vec<_>>(),
            [2]
        );
        assert!(fresh.embeds.is_empty());
    }

    /// Answers one connection per reply and returns the paths asked for.
    async fn serve<const N: usize>(
        replies: [&'static str; N],
    ) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut paths = Vec::new();
            for reply in replies {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap();
                let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                paths.push(
                    request
                        .split_whitespace()
                        .nth(1)
                        .unwrap()
                        .to_owned(),
                );
                socket
                    .write_all(reply.as_bytes())
                    .await
                    .unwrap();
            }
            paths
        });
        (base, server)
    }

    fn attachment(base: &str) -> Attachment {
        serde_json::from_value(serde_json::json!({
            "id": "1", "filename": "a.jpg", "size": 1000,
            "url": format!("{base}/original.jpg"), "proxy_url": format!("{base}/copy.jpg"),
            "content_type": "image/jpeg", "width": 100, "height": 100
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn a_failed_download_scans_discords_copy() {
        let app = crate::app::test_app().await;
        let (base, server) = serve([
            "HTTP/1.1 200 OK\r\ncontent-length: 1000\r\nconnection: close\r\n\r\ncut short",
            "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
        ])
        .await;
        let worker = ImageWorker::new("test");
        let error = scan(&app, &worker, Media::File(&attachment(&base)))
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("Discord's copy"),
            "{error:#}"
        );
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(10), server)
                .await
                .unwrap()
                .unwrap(),
            ["/original.jpg", "/copy.jpg?format=webp&animated=true", "/copy.jpg?format=webp"]
        );
    }

    #[tokio::test]
    async fn a_file_we_cannot_read_is_asked_for_as_discords_copy() {
        let app = crate::app::test_app().await;
        let missing = "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
        for (size, kind) in [(app.config.scam.max_upload_bytes + 1, "image/png"), (1, "image/avif")]
        {
            let (base, server) = serve([missing; 2]).await;
            let file =
                Attachment { size, content_type: Some(kind.to_owned()), ..attachment(&base) };
            let worker = ImageWorker::new("test");
            assert!(
                scan(&app, &worker, Media::File(&file))
                    .await
                    .is_err()
            );
            assert_eq!(
                tokio::time::timeout(std::time::Duration::from_secs(10), server)
                    .await
                    .unwrap()
                    .unwrap(),
                ["/copy.jpg?format=webp&animated=true", "/copy.jpg?format=webp"]
            );
        }
    }

    #[tokio::test]
    async fn a_link_previews_animation_is_asked_for_first() {
        let app = crate::app::test_app().await;
        let missing = "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
        let (base, server) = serve([missing; 3]).await;
        let worker = ImageWorker::new("test");
        let url = format!("{base}/preview.webp?animated=false&ex=1");
        let preview = crate::discord::Preview { url: &url, width: Some(3000), height: Some(3000) };
        assert!(
            scan(&app, &worker, Media::Preview(preview))
                .await
                .is_err()
        );
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(10), server)
                .await
                .unwrap()
                .unwrap(),
            [
                "/preview.webp?ex=1&format=webp&animated=true&width=1870&height=1870",
                "/preview.webp?ex=1&format=webp&width=1870&height=1870",
                "/preview.webp?animated=false&ex=1"
            ]
        );
    }

    #[test]
    fn a_large_animation_is_asked_for_at_a_readable_size() {
        let mut file = attachment("https://media.discordapp.net");
        let copy = |file: &Attachment, animated| {
            let url = discord_copy(Media::File(file), animated).unwrap();
            url.split_once('?')
                .unwrap()
                .1
                .to_owned()
        };
        assert_eq!(copy(&file, true), "format=webp&animated=true");
        (file.width, file.height) = (Some(4000), Some(4000));
        assert_eq!(
            copy(&file, true),
            "format=webp&animated=true&width=1870&height=1870"
        );
        assert_eq!(
            copy(&file, false),
            "format=webp&width=1870&height=1870"
        );
    }

    #[tokio::test]
    async fn a_scan_download_never_follows_a_redirect_off_discord() {
        let app = crate::app::test_app().await;
        let away = "HTTP/1.1 302 Found\r\nlocation: /elsewhere.jpg\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
        let (base, server) = serve([away; 3]).await;
        let worker = ImageWorker::new("test");
        let error = scan(&app, &worker, Media::File(&attachment(&base)))
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("redirect"),
            "{error:#}"
        );
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(10), server)
                .await
                .unwrap()
                .unwrap(),
            ["/original.jpg", "/copy.jpg?format=webp&animated=true", "/copy.jpg?format=webp"]
        );
    }

    #[tokio::test]
    async fn all_lines_together_are_capped() {
        let app = crate::app::test_app().await;
        let queue = ScamQueue::new(&ScamConfig {
            enabled: true,
            queue_capacity: 1000,
            ..app.config.scam.clone()
        })
        .unwrap();
        let message = |id: u64, author: u64| -> Message {
            serde_json::from_value(serde_json::json!({
                "id": id.to_string(), "channel_id": "20", "guild_id": "30",
                "author": {"id": author.to_string(), "username": "a", "discriminator": "0", "avatar": null},
                "content": "", "timestamp": "2026-11-08T00:00:00+00:00", "edited_timestamp": null,
                "tts": false, "mention_everyone": false, "mentions": [], "mention_roles": [],
                "attachments": [], "embeds": [], "pinned": false, "type": 0
            }))
            .unwrap()
        };
        let mut id = 1;
        for author in 100..114 {
            for _ in 0..MAX_QUEUED_PER_MEMBER + MAX_WAITING_PER_MEMBER {
                queue.enqueue(Arc::clone(&app), message(id, author), false);
                id += 1;
            }
        }
        let lines = queue.pending.lock().unwrap();
        assert_eq!(lines.waiting, MAX_WAITING);
        let held: usize = lines
            .members
            .values()
            .map(|p| p.waiting.len())
            .sum();
        assert_eq!(held, MAX_WAITING);
        // Later alts took places from the longest lines instead of being deleted outright.
        let longest = lines
            .members
            .values()
            .map(|p| p.waiting.len())
            .max()
            .unwrap();
        assert!(longest < MAX_WAITING_PER_MEMBER);
        drop(lines);
        // A 4th message while full waits; a longest line's newest is deleted instead.
        let victim = (Id::new(30), Id::new(200));
        for _ in 0..=MAX_QUEUED_PER_MEMBER {
            queue.enqueue(Arc::clone(&app), message(id, 200), false);
            id += 1;
        }
        let lines = queue.pending.lock().unwrap();
        assert_eq!(lines.waiting, MAX_WAITING);
        let waiting = &lines.members[&victim].waiting;
        assert_eq!(waiting.len(), 1);
        assert_eq!(waiting[0].message.id, Id::new(id - 1));
        let held: usize = lines
            .members
            .values()
            .map(|p| p.waiting.len())
            .sum();
        assert_eq!(held, MAX_WAITING);
        // Each alt kept its oldest waiting messages (the 4th it posted onwards), in order.
        let per_alt = (MAX_QUEUED_PER_MEMBER + MAX_WAITING_PER_MEMBER) as u64;
        for author in 100..114u64 {
            let line = &lines.members[&(Id::new(30), Id::new(author))].waiting;
            let first = (author - 100) * per_alt + 1 + MAX_QUEUED_PER_MEMBER as u64;
            for (n, job) in line.iter().enumerate() {
                assert_eq!(job.message.id.get(), first + n as u64);
            }
        }
    }

    #[tokio::test]
    async fn equal_lines_evict_the_one_waiting_longest() {
        let app = crate::app::test_app().await;
        let queue = ScamQueue::new(&ScamConfig {
            enabled: true,
            queue_capacity: 128,
            ..app.config.scam.clone()
        })
        .unwrap();
        let mut rx = queue.rx.lock().unwrap().take().unwrap();
        let message = |id: u64, author: u64| -> Message {
            serde_json::from_value(serde_json::json!({
                "id": id.to_string(), "channel_id": "20", "guild_id": "30",
                "author": {"id": author.to_string(), "username": "a", "discriminator": "0", "avatar": null},
                "content": "", "timestamp": "2026-11-08T00:00:00+00:00", "edited_timestamp": null,
                "tts": false, "mention_everyone": false, "mentions": [], "mention_roles": [],
                "attachments": [], "embeds": [], "pinned": false, "type": 0
            }))
            .unwrap()
        };
        let mut id = 1;
        // 41 alts with 3 queued and 3 waiting, one with 3 queued and 2 waiting.
        for author in 100..141 {
            for _ in 0..6 {
                queue.enqueue(Arc::clone(&app), message(id, author), false);
                id += 1;
            }
        }
        for _ in 0..5 {
            queue.enqueue(Arc::clone(&app), message(id, 141), false);
            id += 1;
        }
        let _scanning = rx.try_recv().unwrap();
        // A member posting now fills the last waiting place with a line as long as the alts'.
        let victim = (Id::new(30), Id::new(200));
        for _ in 0..6 {
            queue.enqueue(Arc::clone(&app), message(id, 200), false);
            id += 1;
        }
        assert_eq!(queue.pending.lock().unwrap().waiting, MAX_WAITING);
        queue.enqueue(Arc::clone(&app), message(id, 141), false);
        let lines = queue.pending.lock().unwrap();
        assert_eq!(lines.members[&victim].waiting.len(), 3);
        assert_eq!(
            lines.members[&(Id::new(30), Id::new(100))]
                .waiting
                .len(),
            2
        );
    }

    #[tokio::test]
    async fn one_member_cannot_fill_the_scan_queue() {
        let app = crate::app::test_app().await;
        let queue =
            ScamQueue::new(&ScamConfig { enabled: true, ..app.config.scam.clone() }).unwrap();
        let message = |id: u64, author: u64| -> Message {
            serde_json::from_value(serde_json::json!({
                "id": id.to_string(), "channel_id": "20", "guild_id": "30",
                "author": {"id": author.to_string(), "username": "a", "discriminator": "0", "avatar": null},
                "content": "", "timestamp": "2026-11-08T00:00:00+00:00", "edited_timestamp": null,
                "tts": false, "mention_everyone": false, "mentions": [], "mention_roles": [],
                "attachments": [], "embeds": [], "pinned": false, "type": 0
            }))
            .unwrap()
        };
        for id in 1..=5 {
            queue.enqueue(Arc::clone(&app), message(id, 7), false);
        }
        queue.enqueue(Arc::clone(&app), message(9, 8), false);
        let mut rx = queue.rx.lock().unwrap().take().unwrap();
        let mut queued = Vec::new();
        while let Ok(job) = rx.try_recv() {
            queued.push((job.message.author.id.get(), job.message.id.get()));
        }
        assert_eq!(queued, [(7, 1), (7, 2), (7, 3), (8, 9)]);
        // The rest are not dropped: each finished scan lets the member's next message in.
        let member = (Id::new(30), Id::new(7));
        queue.done(member);
        assert_eq!(rx.try_recv().unwrap().message.id.get(), 4);
        queue.done(member);
        assert_eq!(rx.try_recv().unwrap().message.id.get(), 5);
        assert!(rx.try_recv().is_err());
        for _ in 0..3 {
            queue.done(member);
        }
        assert!(
            !queue
                .pending
                .lock()
                .unwrap()
                .members
                .contains_key(&member)
        );
    }
}
