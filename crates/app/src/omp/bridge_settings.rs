//! The Teams bridge card on omp's MCP settings page, and what drives it.
//!
//! The switch turns `omp::Bridge` on or off with the host's approval pin
//! changed under it (`OmpHost::repin`), so a session never starts with one
//! state of the registration and the other pin. omp finds MCP servers only
//! when a child starts, so the change restarts the open sessions it concerns
//! (`BridgeModel::sessions_to_restart`): off, every session with the Teams
//! tools, running turn or not. While the bridge is on, a watch reads the
//! approval mode and the restricted folders back whenever `config.yml`
//! changes (and every minute) and sets them again; a new MCP token or port
//! is written into the registration. A turn-off that did not finish stays
//! shown as on (the Teams server may still be registered) and is tried
//! again every minute. The card never shows the token.

use std::hash::{BuildHasher, RandomState};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use ::omp::{
    APPROVAL_MODE_KEY, Bridge, BridgeError, McpEndpoint, RESTRICTED_FOLDERS_KEY, Restored,
    SAFE_APPROVAL_MODE,
};
use gpui_kit::assets::IconName;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use state::omp::{BridgeChange, BridgeModel, BridgeNotice, BridgePhase, OpenSession};

use super::BRIDGE_TAG;
use super::workspace::OmpWorkspace;
use crate::i18n::{tr, tr_with};
use crate::views::widgets::icon;
use crate::{agent_api, runtime, theme};

/// How often the watch looks at `config.yml` while the bridge is on.
const WATCH_TICK: Duration = Duration::from_secs(2);
/// The longest the watch goes without reading the approval mode back.
const REASSERT_EVERY: Duration = Duration::from_secs(60);

/// The MCP URL and a fingerprint of the token: what tells a new token or
/// port. The token itself is not kept, and the fingerprint is keyed with a
/// random value of this run, so it says nothing about the token elsewhere.
type Fingerprint = (String, u64);

/// The app's running MCP server as the bridge registers it.
fn current_endpoint(cx: &App) -> Option<(McpEndpoint, Fingerprint)> {
    static KEY: OnceLock<RandomState> = OnceLock::new();
    let endpoint = agent_api::mcp_endpoint(cx)?;
    let tag = KEY.get_or_init(RandomState::new).hash_one(&endpoint.token);
    let fingerprint = (endpoint.url.clone(), tag);
    Some((McpEndpoint::new(endpoint.url, endpoint.token), fingerprint))
}

/// What the card shows as on: the bridge on, or a turn-off that did not
/// finish (the Teams server may still be registered; it is tried again).
fn shown_on(bridge: &Bridge) -> bool {
    bridge.is_enabled() || bridge.is_turning_off()
}

fn busy(model: &BridgeModel) -> bool {
    matches!(
        model.phase(),
        BridgePhase::TurningOn | BridgePhase::TurningOff
    )
}

/// Wires the bridge of a workspace that just found omp (after the sweep):
/// the lock, the MCP server's endpoint, a restore a crash left, the watch.
pub(super) fn start(ws: &mut OmpWorkspace, cx: &mut Context<OmpWorkspace>) {
    let Some(bridge) = ws.bridge.clone() else {
        return;
    };
    let swept = ws.bridge_model.error().map(str::to_owned);
    ws.bridge_model = BridgeModel::new(shown_on(&bridge), bridge.locked_keys());
    ws.bridge_model.set_error(swept);
    ws.set_locked_settings(bridge.locked_keys(), cx);
    if let Some(api) = agent_api::handle(cx) {
        ws.bridge_api = Some(cx.observe(&api, |ws, _, cx| endpoint_changed(ws, cx)));
    }
    endpoint_changed(ws, cx);
    resume(ws, cx);
    ws.bridge_watch = Some(watch(cx));
}

/// The switch: turns the bridge on (needs the app's MCP server running) or
/// off, then restarts the open sessions the change concerns.
pub(super) fn toggle(ws: &mut OmpWorkspace, on: bool, cx: &mut Context<OmpWorkspace>) {
    if !ws.bridge_model.begin(on) {
        return;
    }
    cx.notify();
    if ws.is_demo() {
        // No omp in the demo: the card and the lock follow the switch.
        let locked: Vec<String> = if on {
            vec![
                APPROVAL_MODE_KEY.to_owned(),
                RESTRICTED_FOLDERS_KEY.to_owned(),
            ]
        } else {
            Vec::new()
        };
        let restored = (!on).then(|| Restored::Previous(SAFE_APPROVAL_MODE.to_owned()));
        ws.bridge_model.finish(on, locked.clone(), Ok(restored));
        ws.set_locked_settings(locked, cx);
        return;
    }
    let (Some(bridge), Some(host), Some(store)) = (ws.bridge.clone(), ws.host(), ws.config_store())
    else {
        ws.bridge_model
            .finish(false, Vec::new(), Err(tr("omp.error.not_ready")));
        return;
    };
    let endpoint = match on {
        true => match current_endpoint(cx) {
            Some(endpoint) => Some(endpoint),
            None => {
                let locked = bridge.locked_keys();
                ws.bridge_model
                    .finish(shown_on(&bridge), locked, Err(tr("omp.bridge.server_off")));
                return;
            }
        },
        false => None,
    };
    let fingerprint = endpoint
        .as_ref()
        .map(|(_, fingerprint)| fingerprint.clone());
    let changed = Arc::clone(&bridge);
    let done = runtime::spawn(async move {
        host.repin(async {
            let outcome = match endpoint {
                Some((endpoint, _)) => changed.enable(endpoint, &store).await.map(|()| None),
                None => changed.disable(&store).await.map(Some),
            };
            let pin = changed.pinned_approval_mode().map(str::to_owned);
            (pin, outcome.map_err(|error| error.to_string()))
        })
        .await
    });
    cx.spawn(async move |this, cx| {
        let outcome = done
            .await
            .unwrap_or_else(|_| Err(tr("omp.error.not_ready")));
        this.update(cx, |ws, cx| {
            let succeeded = outcome.is_ok();
            ws.bridge_model
                .finish(shown_on(&bridge), bridge.locked_keys(), outcome);
            ws.set_locked_settings(bridge.locked_keys(), cx);
            if on && succeeded {
                ws.bridge_endpoint = fingerprint;
            }
            let restarted = match (on, bridge.is_enabled()) {
                (true, true) if succeeded => restart_for(ws, BridgeChange::On, cx),
                // Off, once the registration is gone (the pin with it):
                // before that a restart would only bring the Teams tools back.
                (false, false) if bridge.pinned_approval_mode().is_none() => {
                    restart_for(ws, BridgeChange::Off, cx)
                }
                _ => 0,
            };
            ws.bridge_model.sessions_restarted(restarted);
            cx.notify();
        })
        .ok();
    })
    .detach();
}

/// Restarts the open sessions `change` concerns; how many.
fn restart_for(
    ws: &mut OmpWorkspace,
    change: BridgeChange,
    cx: &mut Context<OmpWorkspace>,
) -> usize {
    let open: Vec<OpenSession> = ws
        .sessions
        .iter()
        .filter(|session| session.live() && !session.closing())
        .map(|session| OpenSession {
            id: session.id.clone(),
            busy: session.busy(),
            pinned: session.pinned(),
        })
        .collect();
    let ids = BridgeModel::sessions_to_restart(change, &open);
    if ids.is_empty() {
        return 0;
    }
    // Off, a running turn stops too: it would keep the Teams tools.
    let include_busy = change == BridgeChange::Off;
    ws.restart_sessions(include_busy, |session| ids.contains(&session.id), cx)
}

/// The app's MCP server started, stopped or got a new token or port: the
/// card says whether omp can reach it, and an on bridge registers the new
/// endpoint (idle sessions with the Teams tools reconnect).
fn endpoint_changed(ws: &mut OmpWorkspace, cx: &mut Context<OmpWorkspace>) {
    let endpoint = current_endpoint(cx);
    if ws.bridge_model.server_off() != endpoint.is_none() {
        ws.bridge_model.set_server_running(endpoint.is_some());
        cx.notify();
    }
    let Some((endpoint, fingerprint)) = endpoint else {
        return;
    };
    let (Some(bridge), Some(host), Some(store)) = (ws.bridge.clone(), ws.host(), ws.config_store())
    else {
        return;
    };
    if !bridge.is_enabled()
        || busy(&ws.bridge_model)
        || ws.bridge_endpoint.as_ref() == Some(&fingerprint)
    {
        return;
    }
    ws.bridge_endpoint = Some(fingerprint);
    let done = runtime::spawn(async move {
        host.repin(async {
            let outcome = bridge.enable(endpoint, &store).await;
            let pin = bridge.pinned_approval_mode().map(str::to_owned);
            (pin, outcome.map_err(|error| error.to_string()))
        })
        .await
    });
    cx.spawn(async move |this, cx| {
        let outcome = done
            .await
            .unwrap_or_else(|_| Err(tr("omp.error.not_ready")));
        this.update(cx, |ws, cx| {
            match outcome {
                Ok(()) => {
                    restart_for(ws, BridgeChange::NewEndpoint, cx);
                }
                Err(error) => {
                    // Tried again on the next change of the endpoint.
                    ws.bridge_endpoint = None;
                    ws.bridge_model.set_error(Some(error));
                }
            }
            cx.notify();
        })
        .ok();
    })
    .detach();
}

/// At start: gives back a mode a crash left unrestored, or holds the asking
/// mode when the bridge is on.
fn resume(ws: &mut OmpWorkspace, cx: &mut Context<OmpWorkspace>) {
    let (Some(bridge), Some(host), Some(store)) = (ws.bridge.clone(), ws.host(), ws.config_store())
    else {
        return;
    };
    let resumed = Arc::clone(&bridge);
    let done = runtime::spawn(async move {
        host.repin(async {
            let outcome = resumed.resume(&store).await;
            (resumed.pinned_approval_mode().map(str::to_owned), outcome)
        })
        .await
    });
    cx.spawn(async move |this, cx| {
        let Ok(outcome) = done.await else {
            return;
        };
        this.update(cx, |ws, cx| {
            ws.set_locked_settings(bridge.locked_keys(), cx);
            if !busy(&ws.bridge_model) {
                let enabled = shown_on(&bridge);
                match outcome {
                    Err(BridgeError::Overridden(layer)) => {
                        ws.bridge_model
                            .finish(enabled, bridge.locked_keys(), Ok(None));
                        ws.bridge_model.overridden(layer);
                    }
                    other => ws.bridge_model.finish(
                        enabled,
                        bridge.locked_keys(),
                        other.map_err(|error| error.to_string()),
                    ),
                }
            }
            cx.notify();
        })
        .ok();
    })
    .detach();
}

/// While the bridge is on: reads the approval mode back after every change
/// of `config.yml` (another `omp config set`, a hand edit, omp itself) and
/// at least every [`REASSERT_EVERY`], and sets the asking mode again.
fn watch(cx: &mut Context<OmpWorkspace>) -> Task<()> {
    cx.spawn(async move |this, cx| {
        let mut seen: Option<(Option<SystemTime>, u64)> = None;
        let mut checked = Instant::now();
        loop {
            cx.background_executor().timer(WATCH_TICK).await;
            let target = this.update(cx, |ws, _| {
                let bridge = ws.bridge.clone()?;
                let store = ws.config_store()?;
                let config = ws.profile()?.agent_dir().join("config.yml");
                (shown_on(&bridge) && !busy(&ws.bridge_model)).then_some((bridge, store, config))
            });
            let Ok(target) = target else {
                // The workspace is gone.
                return;
            };
            let Some((bridge, store, config)) = target else {
                seen = None;
                continue;
            };
            if bridge.is_turning_off() {
                // A turn-off that did not finish: tried again every minute.
                if checked.elapsed() >= REASSERT_EVERY {
                    checked = Instant::now();
                    this.update(cx, |ws, cx| toggle(ws, false, cx)).ok();
                }
                continue;
            }
            let stamp = std::fs::metadata(&config)
                .ok()
                .map(|meta| (meta.modified().ok(), meta.len()));
            let due = stamp != seen || checked.elapsed() >= REASSERT_EVERY;
            seen = stamp;
            if !due {
                continue;
            }
            checked = Instant::now();
            let held = Arc::clone(&bridge);
            let Ok(result) = runtime::spawn(async move { bridge.reassert(&store).await }).await
            else {
                continue;
            };
            // The watch's own write is not a change to react to.
            seen = std::fs::metadata(&config)
                .ok()
                .map(|meta| (meta.modified().ok(), meta.len()));
            this.update(cx, |ws, cx| {
                // A hold that failed took the registration away. Once the
                // settings hold again (the mode may still come from another
                // layer: sessions are pinned), the endpoint is registered
                // again. Only then: a registration that could not be written
                // waits for the endpoint to change.
                let recovered = !held.is_registered()
                    && matches!(result, Ok(_) | Err(BridgeError::Overridden(_)));
                if recovered {
                    ws.bridge_endpoint = None;
                    ws.bridge_model.set_error(None);
                    endpoint_changed(ws, cx);
                }
                match result {
                    Ok(false) if !recovered => return,
                    Ok(false) => {}
                    Ok(true) => ws.bridge_model.reasserted(),
                    Err(BridgeError::Overridden(layer)) => ws.bridge_model.overridden(layer),
                    Err(error @ (BridgeError::UnaskedTools(_) | BridgeError::BashPatterns(_))) => {
                        let stopped = ws.stop_pinned_sessions(cx);
                        ws.bridge_model.rule_refused(error.to_string(), stopped);
                    }
                    Err(error) => ws.bridge_model.set_error(Some(error.to_string())),
                }
                cx.notify();
            })
            .ok();
        }
    })
}

fn line(text: String, color: Hsla) -> Div {
    div().text_size(px(12.)).text_color(color).child(text)
}

fn notice_text(notice: &BridgeNotice) -> String {
    match notice {
        BridgeNotice::Restored(mode) => tr_with("omp.bridge.restored", &[("mode", mode.as_str())]),
        BridgeNotice::KeptAsking { was: Some(mode) } => {
            tr_with("omp.bridge.kept_asking", &[("mode", mode.as_str())])
        }
        BridgeNotice::KeptAsking { was: None } => tr("omp.bridge.kept_asking_unknown"),
        BridgeNotice::Reasserted => tr("omp.bridge.reasserted"),
        BridgeNotice::Overridden(layer) => {
            tr_with("omp.bridge.overridden", &[("layer", layer.as_str())])
        }
    }
}

/// The card: title and switch, status, what it does, the prompt-injection
/// warning (always shown), the lock it holds, and the last outcome.
pub(super) fn card(workspace: &Entity<OmpWorkspace>, cx: &App) -> Div {
    let model = workspace.read(cx).bridge_model.clone();
    let on = model.switch_on();
    let usable = model.can_toggle();
    let stuck = workspace
        .read(cx)
        .bridge
        .as_ref()
        .is_some_and(|bridge| bridge.is_turning_off());
    let target = workspace.clone();
    let switch = div()
        .id("omp-bridge-switch")
        .flex_none()
        .when(usable, |switch| switch.cursor_pointer())
        .when(!usable, |switch| switch.opacity(0.5))
        .on_click(move |_, _, cx| {
            if usable {
                target.update(cx, |ws, cx| toggle(ws, !on, cx));
            }
        })
        .child(app_widgets::views::settings_rows::switch(on));
    let status = match model.phase() {
        BridgePhase::Off => tr("omp.bridge.status_off"),
        BridgePhase::TurningOn => tr("omp.bridge.turning_on"),
        BridgePhase::On if stuck => tr("omp.bridge.status_stuck"),
        BridgePhase::On => tr("omp.bridge.status_on"),
        BridgePhase::TurningOff => tr("omp.bridge.turning_off"),
    };
    let held = model.is_locked(APPROVAL_MODE_KEY);
    v_flex()
        .w_full()
        .gap(px(8.))
        .px(px(14.))
        .py(px(12.))
        .rounded(px(10.))
        .bg(theme::surface_raised())
        .child(
            h_flex()
                .debug_selector(|| BRIDGE_TAG.into())
                .w_full()
                .gap(px(10.))
                .items_center()
                .child(icon(IconName::Plug, 16., theme::text_muted()))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(14.))
                        .font_weight(FontWeight::BOLD)
                        .child(tr("omp.bridge.title")),
                )
                .child(switch),
        )
        .child(line(
            status,
            if on {
                theme::amber()
            } else {
                theme::text_muted()
            },
        ))
        .child(line(tr("omp.bridge.explain"), theme::text_soft()))
        .child(
            h_flex()
                .w_full()
                .gap(px(8.))
                .items_start()
                .px(px(10.))
                .py(px(8.))
                .rounded(px(8.))
                .bg(theme::red())
                .child(icon(IconName::TriangleAlert, 14., theme::white()))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(12.))
                        .text_color(theme::white())
                        .child(tr("omp.bridge.warning")),
                ),
        )
        .when(model.server_off(), |card| {
            card.child(line(tr("omp.bridge.server_off"), theme::amber()))
        })
        .when(held, |card| {
            card.child(
                h_flex()
                    .gap(px(6.))
                    .items_center()
                    .child(icon(IconName::Lock, 12., theme::amber()))
                    .child(line(tr("omp.bridge.lock"), theme::amber())),
            )
        })
        .when_some(model.notice(), |card, notice| {
            card.child(line(notice_text(notice), theme::accent_text()))
        })
        .when(model.restarted() > 0, |card| {
            card.child(line(
                tr_with(
                    "omp.bridge.restarted",
                    &[("count", model.restarted().to_string().as_str())],
                ),
                theme::text_muted(),
            ))
        })
        .when_some(model.error(), |card, error| {
            card.child(line(
                tr_with("omp.bridge.failed", &[("error", error)]),
                theme::red_soft(),
            ))
        })
        .when(model.stopped() > 0, |card| {
            card.child(line(
                tr_with(
                    "omp.bridge.stopped",
                    &[("count", model.stopped().to_string().as_str())],
                ),
                theme::red_soft(),
            ))
        })
}

#[cfg(test)]
mod tests {
    use state::omp::BridgeNotice;

    use super::notice_text;

    #[test]
    fn turning_off_after_yolo_says_the_asking_mode_stays() {
        let text = notice_text(&BridgeNotice::KeptAsking {
            was: Some("yolo".to_owned()),
        });
        assert!(
            text.contains("yolo") && text.contains("always-ask"),
            "{text}"
        );
        let text = notice_text(&BridgeNotice::Restored("write".to_owned()));
        assert!(text.contains("write"), "{text}");
        let text = notice_text(&BridgeNotice::Overridden("overlay".to_owned()));
        assert!(text.contains("overlay"), "{text}");
    }
}
