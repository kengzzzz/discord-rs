pub mod ocr;
pub mod quarantine;
pub mod scam;
pub mod scoring;
pub mod spam;

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use twilight_model::{
    channel::{Message, message::MessageType},
    guild::Permissions,
    id::{
        Id,
        marker::{GuildMarker, RoleMarker, UserMarker},
    },
};

use crate::{
    app::App,
    config::ScamConfig,
    db::{self, quarantine::Reason},
    discord::errors,
    features::relay,
    guild::{ChannelKind, RoleKind},
};

use self::{
    quarantine::{Evidence, MemberLocks},
    scam::ScamQueue,
    spam::{Observed, SpamDetector, Verdict},
};

pub struct Moderation {
    pub spam: SpamDetector,
    pub locks: MemberLocks,
    pub scam: ScamQueue,
    /// Shared by quarantines, exclusive while the Quarantine role setting changes.
    pub quarantine_config: tokio::sync::RwLock<()>,
}

impl Moderation {
    pub fn new(config: &ScamConfig) -> anyhow::Result<Self> {
        Ok(Self {
            spam: SpamDetector::default(),
            locks: MemberLocks::default(),
            scam: ScamQueue::new(config)?,
            quarantine_config: tokio::sync::RwLock::new(()),
        })
    }
}

pub fn start(app: &Arc<App>) {
    scam::start(app);
    let app2 = Arc::clone(app);
    app.spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(120));
        loop {
            tokio::select! {
                () = app2.shutdown.cancelled() => break,
                _ = tick.tick() => {
                    app2.moderation.spam.sweep(Instant::now());
                    app2.moderation.locks.sweep();
                }
            }
        }
    });
}

pub async fn on_message(app: &Arc<App>, message: &Message) -> bool {
    let Some(guild) = message.guild_id else {
        return false;
    };
    if message.author.bot
        || message
            .author
            .system
            .unwrap_or_default()
        || !matches!(
            message.kind,
            MessageType::Regular | MessageType::Reply
        )
    {
        return false;
    }
    let config = app.guild(guild);
    let quarantine_channel = config.channel(ChannelKind::Quarantine);

    // Before the config check, so an open case stays enforced when its setting is unset.
    let user = message.author.id;
    let record = match app
        .db
        .call(move |c| db::quarantine::get(c, guild, user))
        .await
    {
        Ok(record) => record,
        Err(error) => {
            tracing::error!(%error, "quarantine lookup failed");
            None
        }
    };
    if let Some(record) = record {
        // Staff cases may talk to staff here; automatic cases may be hijacked accounts.
        if record.reason == Reason::Manual && Some(message.channel_id) == quarantine_channel {
            return true;
        }
        delete_quarantined(app, guild, message, record);
        return true;
    }
    if config
        .role_id(RoleKind::Quarantine)
        .is_none()
        || quarantine_channel.is_none()
    {
        return false;
    }

    if caught_spamming(app, guild, message).await {
        return true;
    }

    if app
        .moderation
        .scam
        .should_scan(app, guild, message)
    {
        app.moderation.scam.enqueue(
            Arc::clone(app),
            crate::discord::without_reply(message),
            false,
        );
        app.moderation
            .scam
            .enqueue_unseen(app, message);
        return relay_held(app, guild, message);
    }
    false
}

/// Deletes the posts and quarantines the member if this one makes them a spammer.
async fn caught_spamming(app: &Arc<App>, guild: Id<GuildMarker>, message: &Message) -> bool {
    let user = message.author.id;
    let observed = Observed {
        guild,
        user,
        channel: message.channel_id,
        message: message.id,
        content: crate::discord::shown_content(message),
        attachments: crate::discord::shown_attachments(message),
    };
    let roles = message
        .member
        .as_ref()
        .map_or(&[][..], |m| m.roles.as_slice());
    if !spam_exempt(app, guild, user, roles)
        && let Verdict::Spam { kind, messages } = app
            .moderation
            .spam
            .observe(&observed, Instant::now())
    {
        metrics::counter!("spam_detected_total").increment(1);
        let originals: Vec<_> = messages
            .iter()
            .map(|(_, m)| *m)
            .collect();
        relay::delete_copies(app, &originals, true);
        quarantine::delete_messages(app, messages.clone());
        let evidence = Evidence {
            summary: match kind {
                spam::SpamKind::Identical => format!(
                    "ส่งข้อความซ้ำใน {} ช่องภายใน 10 นาที",
                    distinct_channels(&messages)
                ),
                spam::SpamKind::Campaign => format!(
                    "ส่งข้อความรูปแบบเดียวกันใน {} ช่องภายใน 10 นาที",
                    distinct_channels(&messages)
                ),
            },
            excerpt: excerpt(message),
            channel: Some(message.channel_id),
        };
        match quarantine::quarantine(
            app,
            guild,
            &message.author,
            Reason::Spam,
            evidence,
            None,
        )
        .await
        {
            Ok(quarantine::QuarantineOutcome::NotConfigured) => {
                tracing::warn!(
                    guild = guild.get(),
                    "spammer not quarantined: quarantine is not set up"
                );
            }
            Ok(_) => {}
            Err(error) => tracing::error!(%error, "failed to quarantine spammer"),
        }
        return true;
    }
    false
}

/// Edits and Discord's own link previews arrive as updates; only new files and images in them
/// matter. Called on the gateway loop, so it stays cheap.
pub fn wants_update(app: &App, message: &Message) -> bool {
    moderated(app, message).is_some_and(|guild| {
        adds_files(message, db::now())
            || (scans(app, guild) && app.moderation.scam.has_unseen(message))
    })
}

/// Whether an edit just put files in the post. A post's own files are older than the post, and
/// fixing up old posts is not spam.
fn adds_files(message: &Message, now: i64) -> bool {
    const DISCORD_EPOCH: i64 = 1_420_070_400;
    crate::discord::shown_attachments(message)
        .iter()
        .any(|file| {
            let uploaded = (file.id.get() >> 22) as i64 / 1000 + DISCORD_EPOCH;
            file.id.get() > message.id.get() && now - uploaded < spam::WINDOW.as_secs() as i64
        })
}

/// A member with an open case is caught by the scan, which deletes their message.
pub async fn on_update(app: &Arc<App>, message: Message) {
    let Some(guild) = moderated(app, &message) else {
        return;
    };
    let user = message.author.id;
    match app
        .db
        .call(move |c| db::quarantine::get(c, guild, user))
        .await
    {
        Ok(Some(record)) => {
            // As in `on_message`, and without waiting for a scan the queue may drop.
            if record.reason != Reason::Manual
                || Some(message.channel_id)
                    != app
                        .guild(guild)
                        .channel(ChannelKind::Quarantine)
            {
                delete_quarantined(app, guild, &message, record);
            }
            return;
        }
        Ok(None) => {}
        Err(error) => tracing::error!(%error, "quarantine lookup failed"),
    }
    // Files can be edited into posts that looked harmless when they were created. Without the
    // member's roles an administrator can't be told apart.
    if adds_files(&message, db::now())
        && message.member.is_some()
        && caught_spamming(app, guild, &message).await
    {
        return;
    }
    if scans(app, guild) {
        app.moderation
            .scam
            .enqueue_unseen(app, &message);
    }
}

fn delete_quarantined(
    app: &Arc<App>,
    guild: Id<GuildMarker>,
    message: &Message,
    record: db::quarantine::Record,
) {
    let (app2, channel, id, user) = (
        Arc::clone(app),
        message.channel_id,
        message.id,
        message.author.id,
    );
    let _ = app.spawn_cleanup("quarantined_message", async move {
        if let Err(error) = app2
            .http
            .delete_message(channel, id)
            .await
            && !errors::is(&error, errors::UNKNOWN_MESSAGE)
        {
            tracing::warn!(%error, "failed to delete message from quarantined member");
        }
        quarantine::remind(&app2, guild, user, &record).await;
    });
}

/// The gates `on_message` applies before a spam check.
fn moderated(app: &App, message: &Message) -> Option<Id<GuildMarker>> {
    let guild = message.guild_id?;
    if message.author.bot
        || message
            .author
            .system
            .unwrap_or_default()
        || !matches!(
            message.kind,
            MessageType::Regular | MessageType::Reply
        )
    {
        return None;
    }
    let config = app.guild(guild);
    (config
        .role_id(RoleKind::Quarantine)
        .is_some()
        && config
            .channel(ChannelKind::Quarantine)
            .is_some())
    .then_some(guild)
}

fn scans(app: &App, guild: Id<GuildMarker>) -> bool {
    app.moderation.scam.enabled() && app.guild(guild).scam_detect
}

fn relay_held(
    app: &Arc<App>,
    guild: twilight_model::id::Id<twilight_model::id::marker::GuildMarker>,
    message: &Message,
) -> bool {
    let held = !relay::relay_kinds(app, guild, message.channel_id).is_empty();
    if held {
        crate::ai::spawn_on_message(app, message);
    }
    held
}

/// One announcement in four channels would quarantine an admin. Their images are still scanned.
fn spam_exempt(
    app: &App,
    guild: Id<GuildMarker>,
    user: Id<UserMarker>,
    roles: &[Id<RoleMarker>],
) -> bool {
    holds_any(
        app,
        guild,
        user,
        roles,
        Permissions::ADMINISTRATOR,
    )
}

/// @everyone is left out: powers everyone has don't mark anyone as staff.
fn holds_any(
    app: &App,
    guild: Id<GuildMarker>,
    user: Id<UserMarker>,
    roles: &[Id<RoleMarker>],
    permissions: Permissions,
) -> bool {
    app.cache
        .guild(guild)
        .is_some_and(|g| g.owner_id() == user)
        || roles.iter().any(|role| {
            app.cache
                .role(*role)
                .is_some_and(|r| r.permissions.intersects(permissions))
        })
}

fn distinct_channels(messages: &[spam::MessageRef]) -> usize {
    let mut channels: Vec<_> = messages
        .iter()
        .map(|(c, _)| *c)
        .collect();
    channels.sort_unstable();
    channels.dedup();
    channels.len()
}

pub fn excerpt(message: &Message) -> String {
    let mut text = crate::discord::ui::truncate(crate::discord::shown_content(message).trim(), 400);
    let attachments = crate::discord::shown_attachments(message);
    if !attachments.is_empty() {
        if !text.is_empty() {
            text.push('\n');
        }
        let names: Vec<String> = attachments
            .iter()
            .take(5)
            .map(|a| crate::discord::ui::truncate(&a.filename, 80))
            .collect();
        text.push_str(&format!("ไฟล์แนบ: {}", names.join(", ")));
    }
    text
}

#[cfg(test)]
mod tests {
    use twilight_model::gateway::{event::Event, payload::incoming::RoleCreate};

    use super::*;

    #[tokio::test]
    async fn only_new_images_in_a_members_update_are_wanted() {
        let app = crate::app::test_app().await;
        let guild = Id::new(30);
        let update = |bot: bool| -> Message {
            serde_json::from_value(serde_json::json!({
                "id": "1000", "channel_id": "20", "guild_id": "30",
                "author": {"id": "7", "username": "a", "discriminator": "0", "avatar": null, "bot": bot},
                "content": "look", "timestamp": "2026-11-08T00:00:00+00:00", "edited_timestamp": null,
                "tts": false, "mention_everyone": false, "mentions": [], "mention_roles": [],
                "attachments": [], "pinned": false, "type": 0,
                "embeds": [{"type": "", "thumbnail": {"url": "",
                    "proxy_url": "https://images-ext-1.discordapp.net/external/p"}}]
            }))
            .unwrap()
        };
        assert!(!wants_update(&app, &update(false)));
        app.guilds
            .set_scam_detect(guild, true)
            .await
            .unwrap();
        app.guilds
            .set_role(
                guild,
                RoleKind::Quarantine,
                crate::guild::RoleBinding { id: Id::new(5), self_assignable: false },
            )
            .await
            .unwrap();
        assert!(!wants_update(&app, &update(false)));
        app.guilds
            .set_channel(guild, ChannelKind::Quarantine, Id::new(6))
            .await
            .unwrap();
        assert!(wants_update(&app, &update(false)));
        assert!(!wants_update(&app, &update(true)));
        assert!(
            app.moderation
                .scam
                .unseen(update(false))
                .is_some()
        );
        assert!(!wants_update(&app, &update(false)));
    }

    #[tokio::test]
    async fn only_files_just_edited_in_count_as_spam() {
        let app = crate::app::test_app().await;
        let (guild, user) = (Id::new(30), Id::new(7));
        app.guilds
            .set_role(
                guild,
                RoleKind::Quarantine,
                crate::guild::RoleBinding { id: Id::new(5), self_assignable: false },
            )
            .await
            .unwrap();
        app.guilds
            .set_channel(guild, ChannelKind::Quarantine, Id::new(6))
            .await
            .unwrap();
        let snowflake =
            |ago: Duration| ((db::now() as u64 - ago.as_secs() - 1_420_070_400) * 1000) << 22;
        let update = |n: u64, posted: Duration, uploaded: Duration, member: bool| -> Message {
            let mut message = serde_json::json!({
                "id": (snowflake(posted) + n).to_string(), "channel_id": (20 + n).to_string(),
                "guild_id": "30", "content": ".",
                "author": {"id": "7", "username": "a", "discriminator": "0", "avatar": null},
                "timestamp": "2026-11-08T00:00:00+00:00", "edited_timestamp": null,
                "tts": false, "mention_everyone": false, "mentions": [], "mention_roles": [],
                "pinned": false, "type": 0, "embeds": [],
                "attachments": [{
                    "id": (snowflake(uploaded) + n).to_string(), "filename": "a.mp4", "size": 10,
                    "url": "https://cdn.discordapp.com/a.mp4",
                    "proxy_url": "https://media.discordapp.net/a.mp4",
                    "content_type": "video/mp4", "width": 960, "height": 1280
                }]
            });
            if member {
                message["member"] = serde_json::json!({"roles": [], "joined_at": null,
                    "deaf": false, "mute": false, "flags": 0});
            }
            serde_json::from_value(message).unwrap()
        };
        let (day, minute, second) = (
            Duration::from_secs(86_400),
            Duration::from_secs(60),
            Duration::from_secs(1),
        );
        // Old posts touched up now, a link preview on a new post, and a day-old edit.
        for (posted, uploaded) in [(day, day + second), (second, 2 * second), (2 * day, day)] {
            assert!(!wants_update(
                &app,
                &update(0, posted, uploaded, true)
            ));
        }
        on_update(&app, update(0, minute, second, false)).await;
        assert_eq!(app.moderation.spam.remembered(), 0);
        for n in 0..3 {
            let edited = update(n, minute, second, true);
            assert!(wants_update(&app, &edited));
            on_update(&app, edited.clone()).await;
            on_update(&app, edited).await;
        }
        assert_eq!(app.moderation.spam.remembered(), 3);
        let last = update(3, minute, second, true);
        let verdict = app.moderation.spam.observe(
            &Observed {
                guild,
                user,
                channel: last.channel_id,
                message: last.id,
                content: &last.content,
                attachments: &last.attachments,
            },
            Instant::now(),
        );
        assert!(
            matches!(&verdict, Verdict::Spam { messages, .. } if messages.len() == 4),
            "{verdict:?}"
        );
    }

    #[tokio::test]
    async fn administrators_are_exempt_from_spam_checks() {
        let app = crate::app::test_app().await;
        let guild = Id::new(77);
        for (id, permissions) in [
            (77u64, Permissions::SEND_MESSAGES),
            (
                501,
                Permissions::MANAGE_MESSAGES | Permissions::KICK_MEMBERS,
            ),
            (502, Permissions::ADMINISTRATOR),
        ] {
            let role = serde_json::from_value(serde_json::json!({
                "id": id.to_string(), "name": format!("r{id}"), "color": 0, "hoist": false,
                "colors": {"primary_color": 0}, "position": 1,
                "permissions": permissions.bits().to_string(), "managed": false,
                "mentionable": false, "flags": 0
            }))
            .unwrap();
            app.cache
                .update(&Event::RoleCreate(RoleCreate {
                    guild_id: guild,
                    role,
                }));
        }
        let user = Id::new(9);
        assert!(!spam_exempt(&app, guild, user, &[]));
        assert!(!spam_exempt(&app, guild, user, &[Id::new(501)]));
        // Manage Messages counts as staff for a scam image (deleted, not quarantined).
        assert!(holds_any(
            &app,
            guild,
            user,
            &[Id::new(501)],
            scam::STAFF
        ));
        assert!(!holds_any(&app, guild, user, &[], scam::STAFF));
        assert!(spam_exempt(
            &app,
            guild,
            user,
            &[Id::new(501), Id::new(502)]
        ));
    }
}
