use anyhow::{Context, Result};
use futures_util::stream::{select_all, StreamExt};
use ksni::TrayMethods;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use zbus::names::BusName;
use zbus::{Connection, MatchRule, MessageStream};

use logind_idle_control::dbus::{self, Coverage};
use logind_idle_control::{get_current_session, SessionInfo};

#[path = "mod.rs"]
mod tray_impl;
use tray_impl::IdleControlTray;

const CONTROL_NAME: &str = "com.logind.IdleControl";
const STATUS_NOTIFIER_WATCHER: &str = "org.kde.StatusNotifierWatcher";
const WATCHER_POLL_INTERVAL: Duration = Duration::from_secs(2);
const WAIT_LOG_INTERVAL: Duration = Duration::from_secs(30);

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let session = get_current_session().await?;
    tracing::info!("Starting tray for session {}", session.id);

    let tray = IdleControlTray {
        coverage: Coverage::Inactive,
        session_id: session.id.clone(),
        icon_invalidated: false,
    };

    // Wait for the tray host instead of crashing when the watcher appears late.
    let handle = spawn_tray_when_watcher_available(&tray).await?;
    let handle = Arc::new(Mutex::new(handle));

    let handle_clone = Arc::clone(&handle);
    let session_clone = session.clone();
    tokio::spawn(async move {
        if let Err(e) = follow_daemon(handle_clone, &session_clone).await {
            tracing::error!("Daemon listener error: {}", e);
        }
    });

    // Listen for icon-theme changes and force tray icon refresh
    let handle_clone = Arc::clone(&handle);
    tokio::spawn(async move {
        if let Err(e) = listen_theme_changes(handle_clone).await {
            tracing::error!("Theme change listener error: {}", e);
        }
    });

    tracing::info!("Tray icon running, press Ctrl+C to exit");

    // Keep running until signal
    tokio::signal::ctrl_c().await?;
    tracing::info!("Shutting down tray");
    Ok(())
}

fn get_object_path_for_session(session: &SessionInfo) -> String {
    format!(
        "/com/logind/IdleControl/session_{}",
        session.id.replace('-', "_")
    )
}

async fn spawn_tray_when_watcher_available(
    tray: &IdleControlTray,
) -> Result<ksni::Handle<tray_impl::IdleControlTray>> {
    let watcher_name = BusName::try_from(STATUS_NOTIFIER_WATCHER)
        .context("Invalid StatusNotifierWatcher bus name")?;
    let connection = Connection::session()
        .await
        .context("Failed to connect to session D-Bus for tray host detection")?;
    let proxy = zbus::fdo::DBusProxy::new(&connection)
        .await
        .context("Failed to create D-Bus proxy for tray host detection")?;

    let mut has_waited = false;
    let mut last_wait_log = None;

    loop {
        if proxy
            .name_has_owner(watcher_name.clone())
            .await
            .context("Failed to query StatusNotifierWatcher ownership")?
        {
            tracing::info!("StatusNotifierWatcher detected; registering tray icon");

            match tray.clone().spawn().await {
                Ok(handle) => {
                    if has_waited {
                        tracing::info!("Tray icon registered after waiting for tray host");
                    } else {
                        tracing::info!("Tray icon registered");
                    }
                    return Ok(handle);
                }
                Err(err) => {
                    let watcher_still_available = proxy
                        .name_has_owner(watcher_name.clone())
                        .await
                        .context(
                            "Failed to re-check StatusNotifierWatcher ownership after tray registration error",
                        )?;

                    if watcher_still_available {
                        tracing::error!(
                            "Tray registration failed while StatusNotifierWatcher was available: {}",
                            err
                        );
                        return Err(err).context(
                            "Failed to register tray icon while StatusNotifierWatcher was available",
                        );
                    }

                    has_waited = true;
                    last_wait_log = Some(Instant::now());
                    tracing::info!("Tray registration raced with watcher disappearance; retrying");
                }
            }
        } else {
            let now = Instant::now();
            match last_wait_log {
                None => {
                    tracing::info!(
                        "StatusNotifierWatcher not available yet; waiting for tray host"
                    );
                    last_wait_log = Some(now);
                }
                Some(last_log) if now.duration_since(last_log) >= WAIT_LOG_INTERVAL => {
                    tracing::info!("Still waiting for StatusNotifierWatcher to appear");
                    last_wait_log = Some(now);
                }
                Some(_) => {
                    tracing::debug!("StatusNotifierWatcher still unavailable; continuing to wait");
                }
            }

            has_waited = true;
        }

        tokio::time::sleep(WATCHER_POLL_INTERVAL).await;
    }
}

async fn follow_daemon(
    handle: Arc<Mutex<ksni::Handle<tray_impl::IdleControlTray>>>,
    session: &SessionInfo,
) -> Result<()> {
    let object_path = get_object_path_for_session(session);

    let connection = Connection::session()
        .await
        .context("Failed to connect to session D-Bus")?;

    let rules = [
        MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .path(object_path.as_str())
            .interface(CONTROL_NAME)
            .member("StateChanged")
            .build()?,
        MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .path(object_path.as_str())
            .interface("org.freedesktop.DBus.Properties")
            .member("PropertiesChanged")
            .arg(0, CONTROL_NAME)
            .build()?,
        MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender("org.freedesktop.DBus")
            .interface("org.freedesktop.DBus")
            .member("NameOwnerChanged")
            .arg(0, CONTROL_NAME)
            .build()?,
    ];
    let mut streams = Vec::new();
    for rule in rules {
        streams.push(MessageStream::for_match_rule(rule, &connection, None).await?);
    }
    let mut changes = select_all(streams);

    tracing::info!("Following the daemon on {}", object_path);

    loop {
        match dbus::observe_coverage(&connection, session).await {
            Ok(coverage) => {
                tracing::info!("Coverage: {}", coverage.as_str());
                let h = handle.lock().await;
                h.update(|tray| {
                    tray.coverage = coverage;
                })
                .await;
            }
            Err(e) => tracing::warn!("Failed to read the daemon state: {:#}", e),
        }
        if changes.next().await.is_none() {
            return Ok(());
        }
    }
}

/// Listen for icon-theme gsettings changes and force tray icon re-resolution.
/// When lmtt switches themes, it changes org.gnome.desktop.interface icon-theme
/// (e.g. breeze → breeze-dark). We need waybar to re-fetch our icon from the
/// new theme, so we invalidate the icon name to trigger ksni's NewIcon signal.
async fn listen_theme_changes(
    handle: Arc<Mutex<ksni::Handle<tray_impl::IdleControlTray>>>,
) -> Result<()> {
    let connection = Connection::session()
        .await
        .context("Failed to connect to session D-Bus for theme changes")?;

    // Watch for dconf changes on org.gnome.desktop.interface (covers icon-theme, color-scheme)
    let match_rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface("ca.desrt.dconf.Writer")
        .member("Notify")
        .build()?;

    let proxy = zbus::fdo::DBusProxy::new(&connection).await?;
    proxy.add_match_rule(match_rule).await?;

    let mut stream = zbus::MessageStream::from(&connection);

    tracing::info!("Listening for icon-theme changes");

    while let Some(msg) = stream.next().await {
        if let Ok(msg) = msg {
            if let Some(member) = msg.header().member() {
                if member.as_str() == "Notify" {
                    // dconf Notify sends (path, keys, tag)
                    if let Ok((path, _, _)) = msg.body().deserialize::<(&str, Vec<&str>, &str)>() {
                        if path.contains("desktop/interface") {
                            tracing::info!("Icon theme changed, debouncing before refresh");
                            // Debounce: wait for all gsettings keys to settle
                            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                            // Drain any additional notifications that queued up
                            while let Ok(Some(_)) = tokio::time::timeout(
                                std::time::Duration::from_millis(50),
                                stream.next(),
                            )
                            .await
                            {}
                            // Single invalidation cycle
                            let h = handle.lock().await;
                            h.update(|tray| {
                                tray.icon_invalidated = true;
                            })
                            .await;
                            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                            h.update(|tray| {
                                tray.icon_invalidated = false;
                            })
                            .await;
                            tracing::info!("Tray icon refreshed");
                        }
                    }
                }
            }
        }
    }

    Ok(())
}
