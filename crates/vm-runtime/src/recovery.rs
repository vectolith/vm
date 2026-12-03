use anyhow::{Context, Result};
use serde_json::Value;
use vm_state::{Registry, VmRecord, VmStatus};

use crate::Runtime;

/// Outcome of reconciling one durable VM record with the host process and QMP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveryAction {
    AlreadyHealthy,
    PromotedToRunning,
    MarkedStopped,
    MarkedFailed,
    ProcessStillStopping,
    ProcessStateUnverified,
    UnexpectedProcess,
}

/// A recovery observation is retained even when no safe automatic mutation is possible.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryItem {
    pub vm_id: String,
    pub previous_status: VmStatus,
    pub action: RecoveryAction,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    pub items: Vec<RecoveryItem>,
}

impl RecoveryReport {
    pub fn unresolved(&self) -> usize {
        self.items.iter().filter(|item| matches!(
            item.action,
            RecoveryAction::ProcessStillStopping
                | RecoveryAction::ProcessStateUnverified
                | RecoveryAction::UnexpectedProcess
        )).count()
    }
}

/// Reconcile persisted VM lifecycle state after a service restart.
///
/// This function never starts or kills a VM. It only verifies existing QEMU
/// processes and repairs lifecycle records when the observed outcome is clear.
pub async fn recover_registry(registry: &Registry) -> Result<RecoveryReport> {
    let records = registry.list().context("listing persisted VM records")?;
    let mut report = RecoveryReport::default();

    for record in records {
        report.items.push(recover_one(registry, record).await?);
    }

    Ok(report)
}

async fn recover_one(registry: &Registry, record: VmRecord) -> Result<RecoveryItem> {
    let vm_id = record.config.vm.uuid.to_string();
    let previous_status = record.status;
    let running = match Runtime::is_running(&record.pidfile, &record.qmp_socket) {
        Ok(value) => value,
        Err(error) => {
            return Ok(RecoveryItem {
                vm_id,
                previous_status,
                action: RecoveryAction::ProcessStateUnverified,
                detail: Some(error.to_string()),
            });
        }
    };

    if !running {
        let (next, action) = match previous_status {
            VmStatus::Starting | VmStatus::Running | VmStatus::Failed =>
                (Some(VmStatus::Failed), RecoveryAction::MarkedFailed),
            VmStatus::Stopping => (Some(VmStatus::Stopped), RecoveryAction::MarkedStopped),
            _ => (None, RecoveryAction::AlreadyHealthy),
        };
        if let Some(next) = next {
            registry.transition(record.config.vm.uuid, next, Some(
                "recovery detected that the QEMU process is no longer running".into()
            )).context("persisting recovered VM state")?;
            return Ok(RecoveryItem {
                vm_id,
                previous_status,
                action,
                detail: Some("QEMU process is absent".into()),
            });
        }
        return Ok(RecoveryItem {
            vm_id,
            previous_status,
            action,
            detail: None,
        });
    }

    let qmp = match Runtime::qmp_command(&record.qmp_socket, "query-status").await {
        Ok(value) => value,
        Err(error) => {
            return Ok(RecoveryItem {
                vm_id,
                previous_status,
                action: RecoveryAction::ProcessStateUnverified,
                detail: Some(format!("QEMU process exists but QMP verification failed: {error}")),
            });
        }
    };
    let guest_status = qmp.pointer("/return/status").and_then(Value::as_str);

    match previous_status {
        VmStatus::Starting if matches!(guest_status, Some("running" | "paused")) => {
            registry.transition(record.config.vm.uuid, VmStatus::Running, None)
                .context("promoting recovered VM to running")?;
            Ok(RecoveryItem {
                vm_id,
                previous_status,
                action: RecoveryAction::PromotedToRunning,
                detail: Some(format!("QMP reports guest status {}", guest_status.unwrap())),
            })
        }
        VmStatus::Running if matches!(guest_status, Some("running" | "paused")) => {
            Ok(RecoveryItem {
                vm_id,
                previous_status,
                action: RecoveryAction::AlreadyHealthy,
                detail: Some(format!("QMP reports guest status {}", guest_status.unwrap())),
            })
        }
        VmStatus::Stopping => Ok(RecoveryItem {
            vm_id,
            previous_status,
            action: RecoveryAction::ProcessStillStopping,
            detail: Some("QEMU remains alive; recovery will not interrupt shutdown".into()),
        }),
        _ => Ok(RecoveryItem {
            vm_id,
            previous_status,
            action: RecoveryAction::UnexpectedProcess,
            detail: Some(format!(
                "QEMU is alive with guest status {:?}, but persisted lifecycle state is {}",
                guest_status,
                previous_status.as_str()
            )),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_counts_only_unresolved_recovery_items() {
        let report = RecoveryReport {
            items: vec![
                RecoveryItem {
                    vm_id: "vm-1".into(),
                    previous_status: VmStatus::Running,
                    action: RecoveryAction::AlreadyHealthy,
                    detail: None,
                },
                RecoveryItem {
                    vm_id: "vm-2".into(),
                    previous_status: VmStatus::Stopping,
                    action: RecoveryAction::ProcessStillStopping,
                    detail: None,
                },
            ],
        };
        assert_eq!(report.unresolved(), 1);
    }
}
