//! Connection-scoped relay hold-to-test lease manager.
//!
//! Hold-to-test delegates to [`ControlService::hold_channel`], which energizes
//! one physical relay channel ON and guarantees it is driven OFF on the exact
//! same physical channel when:
//! - the client calls `stop_hold`,
//! - the client connection disconnects or times out (`release_client`), or
//! - the daemon shuts down (`release_all`).
//!
//! At most one active hold lease per client connection is allowed, and two
//! connections cannot hold the same `(dut_id, channel)` concurrently.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use duthub_core::alerts::{AlertCenter, AlertCode, AlertLevel, AlertSource, AlertText};
use duthub_core::model::DutConfig;
use duthub_core::util::lock_unpoisoned;
use duthub_device::control::ControlService;
use thiserror::Error;
use tokio::sync::{broadcast, oneshot};

use crate::core::{DaemonEvent, report_alert};

/// Errors returned by [`HoldLeaseManager`].
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum HoldError {
    #[error("relay channel {channel} on DUT '{dut_id}' is already held by another connection")]
    Busy { dut_id: String, channel: u8 },
    #[error("failed to start relay hold worker: {0}")]
    Worker(String),
}

struct ActiveHold {
    dut_id: String,
    channel: u8,
    release_tx: Option<oneshot::Sender<()>>,
    join: Option<JoinHandle<Result<(), String>>>,
}

impl ActiveHold {
    fn release_and_join(mut self) -> Result<(), String> {
        if let Some(tx) = self.release_tx.take() {
            let _ = tx.send(());
        }
        match self.join.take() {
            Some(handle) => handle
                .join()
                .unwrap_or_else(|_| Err("relay hold worker panicked".into())),
            None => Ok(()),
        }
    }
}

/// Manages active relay hold-to-test leases across all client connections.
pub struct HoldLeaseManager {
    control: Arc<ControlService>,
    /// Shared alert center and the event stream that pushes accepted alerts to
    /// connected thin clients.
    alerts: Option<(Arc<Mutex<AlertCenter>>, broadcast::Sender<DaemonEvent>)>,
    active: Mutex<HashMap<u64, ActiveHold>>,
}

impl std::fmt::Debug for HoldLeaseManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = lock_unpoisoned(&self.active).len();
        f.debug_struct("HoldLeaseManager")
            .field("active_holds", &count)
            .finish_non_exhaustive()
    }
}

impl HoldLeaseManager {
    /// Create a manager around the shared control service.
    ///
    /// `alerts` receives a structured `ControlFailed` warning when a hold
    /// worker fails after it was admitted (legacy `poll_relay_press` feedback).
    /// The warning is queued in the center and pushed to connected thin
    /// clients in one step; an alert that is only queued stays invisible until
    /// a client reconnects and reads the pending list.
    #[must_use]
    pub fn new(
        control: Arc<ControlService>,
        alerts: Option<(Arc<Mutex<AlertCenter>>, broadcast::Sender<DaemonEvent>)>,
    ) -> Self {
        Self {
            control,
            alerts,
            active: Mutex::new(HashMap::new()),
        }
    }

    /// Start holding `channel` ON for `client_id` on `dut`.
    ///
    /// If `client_id` already holds another channel, its previous hold is
    /// released first before starting the new one.
    pub fn start_hold(&self, client_id: u64, dut: DutConfig, channel: u8) -> Result<(), HoldError> {
        let dut_id = dut.id.clone();
        let previous = {
            let mut map = lock_unpoisoned(&self.active);
            for (&other_client, hold) in map.iter() {
                if other_client != client_id && hold.dut_id == dut_id && hold.channel == channel {
                    return Err(HoldError::Busy { dut_id, channel });
                }
            }
            map.remove(&client_id)
        };
        if let Some(prev) = previous {
            let _ = prev.release_and_join();
        }

        let (release_tx, release_rx) = oneshot::channel::<()>();
        let control = self.control.clone();
        let alerts = self.alerts.clone();
        let alert_dut_id = dut_id.clone();
        // Alerts address the operator, so they name the DUT rather than its id.
        let alert_dut_name = dut.name.clone();
        let join = std::thread::Builder::new()
            .name(format!("duthub-hold-{client_id}"))
            .spawn(move || {
                let result = control
                    .hold_channel(&dut, channel, release_rx)
                    .map_err(|err| err.to_string());
                if let Err(error) = &result
                    && let Some((center, events_tx)) = alerts.as_ref()
                {
                    let text = AlertText::templated(
                        AlertCode::ControlFailed,
                        vec![
                            ("dut".into(), alert_dut_name),
                            ("action".into(), format!("relay hold test CH{channel}")),
                            ("error".into(), error.clone()),
                        ],
                    );
                    let _ = report_alert(
                        center,
                        events_tx,
                        &alert_dut_id,
                        AlertSource::Control,
                        AlertLevel::Warning,
                        text,
                    );
                }
                result
            })
            .map_err(|err| HoldError::Worker(err.to_string()))?;

        lock_unpoisoned(&self.active).insert(
            client_id,
            ActiveHold {
                dut_id,
                channel,
                release_tx: Some(release_tx),
                join: Some(join),
            },
        );
        Ok(())
    }

    /// Release the active hold owned by `client_id` and wait for OFF to finish.
    pub fn stop_hold(&self, client_id: u64) -> Result<(), String> {
        let active = lock_unpoisoned(&self.active).remove(&client_id);
        match active {
            Some(hold) => hold.release_and_join(),
            None => Ok(()),
        }
    }

    /// Release any hold owned by a disconnecting client.
    pub fn release_client(&self, client_id: u64) {
        let _ = self.stop_hold(client_id);
    }

    /// Release every active hold and join all worker threads (called on shutdown).
    pub fn release_all(&self) {
        let drained: Vec<ActiveHold> = lock_unpoisoned(&self.active)
            .drain()
            .map(|(_, hold)| hold)
            .collect();
        for hold in drained {
            let _ = hold.release_and_join();
        }
    }

    /// Number of currently active hold leases.
    #[must_use]
    pub fn active_count(&self) -> usize {
        lock_unpoisoned(&self.active).len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use async_trait::async_trait;
    use duthub_core::ApprovalManager;
    use duthub_core::backend::{ControlBackend, ControlTarget};
    use duthub_core::error::{DeviceError, DeviceResult};

    struct FailingBackend;

    #[async_trait]
    impl ControlBackend for FailingBackend {
        async fn power(&self, _target: &ControlTarget, _on: bool) -> DeviceResult<()> {
            Err(DeviceError::NotFound)
        }

        async fn reset(&self, _target: &ControlTarget) -> DeviceResult<()> {
            Err(DeviceError::NotFound)
        }

        async fn power_key(&self, _target: &ControlTarget, _long_press: bool) -> DeviceResult<()> {
            Err(DeviceError::NotFound)
        }
    }

    fn dut_with_reset_channel() -> DutConfig {
        serde_json::from_value(serde_json::json!({
            "id": "dut-a",
            "name": "Board",
            "serial": {"host": "local", "port": "COM8"},
            "relay": {
                "mode": "usb_serial",
                "host": "local",
                "node": "COM25",
                "driver": "CH340",
                "channels": {"reset": 1}
            }
        }))
        .expect("DUT config")
    }

    #[test]
    fn failed_hold_reports_a_control_failure_alert() {
        let backend: Arc<dyn ControlBackend> = Arc::new(FailingBackend);
        let control = Arc::new(ControlService::new(
            Some(backend),
            Arc::new(ApprovalManager::new()),
        ));
        let alerts = Arc::new(Mutex::new(AlertCenter::default()));
        let (events_tx, mut events) = broadcast::channel(16);
        let holds = HoldLeaseManager::new(control, Some((alerts.clone(), events_tx)));

        holds
            .start_hold(1, dut_with_reset_channel(), 1)
            .expect("worker starts before the first ON attempt");

        // The worker reports the failure as soon as the backend rejects ON;
        // it does not wait for the client to release the hold. The alert is
        // pushed to subscribers, not only queued for the next reconnect.
        let event = events
            .blocking_recv()
            .expect("a failed hold must be pushed to thin clients");
        let DaemonEvent::Alert { item: pushed } = event else {
            panic!("expected an alert event, got {event:?}");
        };
        assert_eq!(pushed.source, AlertSource::Control);
        assert!(matches!(
            &pushed.text,
            AlertText::Templated {
                code: AlertCode::ControlFailed,
                args
            } if args.contains(&("dut".to_owned(), "Board".to_owned()))
        ));
        assert!(
            lock_unpoisoned(&alerts)
                .pending_items()
                .iter()
                .any(|pending| pending.id == pushed.id),
            "the pushed alert must also wait in the pending list"
        );

        assert!(holds.stop_hold(1).is_err(), "the worker error is returned");
    }
}
