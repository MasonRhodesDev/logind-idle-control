use ksni::menu::StandardItem;
use ksni::{MenuItem, OfflineReason, Tray};

use logind_idle_control::dbus::{self, Coverage};

#[derive(Clone)]
pub struct IdleControlTray {
    pub coverage: Coverage,
    pub session_id: String,
    /// When true, icon_name returns a dummy value to force ksni to emit NewIcon.
    /// Set true, call update, then set false and call update again.
    pub icon_invalidated: bool,
}

impl Tray for IdleControlTray {
    fn id(&self) -> String {
        format!("logind-idle-control-{}", self.session_id)
    }

    fn icon_name(&self) -> String {
        if self.icon_invalidated {
            // Return a known-valid icon so ksni detects a change and emits NewIcon
            // without showing a missing-icon placeholder during the transition
            return "content-loading-symbolic".into();
        }
        match self.coverage {
            Coverage::Inactive => "caffeine-cup-empty-symbolic".into(),
            Coverage::LogindOnly | Coverage::Full => "caffeine-cup-full-symbolic".into(),
        }
    }

    fn title(&self) -> String {
        "Idle Inhibitor".into()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        let (title, description) = match self.coverage {
            Coverage::Inactive => ("Idle inhibitor: disabled", "System can go idle normally"),
            Coverage::LogindOnly => (
                "Idle inhibitor: ENABLED (logind only)",
                Coverage::LOGIND_ONLY_NOTE,
            ),
            Coverage::Full => ("Idle inhibitor: ENABLED", "System will not go idle"),
        };
        ksni::ToolTip {
            title: title.into(),
            description: description.into(),
            ..Default::default()
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        tokio::spawn(async {
            if let Err(e) = dbus::toggle().await {
                tracing::error!("Failed to toggle: {}", e);
            }
        });
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let half_state = (self.coverage == Coverage::LogindOnly).then(|| {
            StandardItem {
                label: Coverage::LOGIND_ONLY_SUMMARY.into(),
                enabled: false,
                ..Default::default()
            }
            .into()
        });
        let toggle = StandardItem {
            label: match self.coverage {
                Coverage::Inactive => "Enable Idle Inhibitor".into(),
                Coverage::LogindOnly | Coverage::Full => "Disable Idle Inhibitor".into(),
            },
            activate: Box::new(|_| {
                tokio::spawn(async {
                    if let Err(e) = dbus::toggle().await {
                        tracing::error!("Failed to toggle: {}", e);
                    }
                });
            }),
            ..Default::default()
        }
        .into();
        half_state.into_iter().chain([toggle]).collect()
    }

    fn watcher_offline(&self, _reason: OfflineReason) -> bool {
        tracing::warn!("StatusNotifierWatcher went offline, will retry");
        true // Return true to keep running
    }
}
