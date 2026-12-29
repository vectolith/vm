use anyhow::{Context, Result};
use serde_json::Value;
use vm_core::InstanceState;
use vm_state::{Registry, TenancyStore, VmRecord, VmStatus};

use crate::{
    Runtime,
    cgroup::{CgroupLimits, InstanceCgroup},
};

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
        self.items
            .iter()
            .filter(|item| {
                matches!(
                    item.action,
                    RecoveryAction::ProcessStillStopping
                        | RecoveryAction::ProcessStateUnverified
                        | RecoveryAction::UnexpectedProcess
                )
            })
            .count()
    }
}

/// Result for one tenant-scoped logical instance and its runtime binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TenantRecoveryItem {
    pub application_id: String,
    pub tenant_id: String,
    pub instance_id: String,
    pub runtime_vm_id: String,
    pub runtime_action: RecoveryAction,
    pub logical_state_before: InstanceState,
    pub logical_state_after: InstanceState,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TenantRecoveryReport {
    pub items: Vec<TenantRecoveryItem>,
}

impl TenantRecoveryReport {
    pub fn unresolved(&self) -> usize {
        self.items
            .iter()
            .filter(|item| {
                matches!(
                    item.runtime_action,
                    RecoveryAction::ProcessStillStopping
                        | RecoveryAction::ProcessStateUnverified
                        | RecoveryAction::UnexpectedProcess
                ) || item
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("was not applied"))
            })
            .count()
    }
}

/// Reconcile tenant-level instances through their durable runtime bindings.
///
/// Runtime IDs are opaque in the tenancy API and parsed only inside this
/// implementation. No VM is started or terminated by this operation.
pub async fn recover_tenant_instances(
    store: &TenancyStore,
    registry: &Registry,
) -> Result<TenantRecoveryReport> {
    let bindings = store
        .list_bound_instances()
        .context("listing tenant instances with runtime bindings")?;
    let mut report = TenantRecoveryReport::default();

    for (instance, binding) in bindings {
        let runtime_uuid = match uuid::Uuid::parse_str(&binding.runtime_vm_id) {
            Ok(id) => id,
            Err(error) => {
                report.items.push(TenantRecoveryItem {
                    application_id: binding.application_id.to_string(),
                    tenant_id: binding.tenant_id.to_string(),
                    instance_id: binding.instance_id.to_string(),
                    runtime_vm_id: binding.runtime_vm_id,
                    runtime_action: RecoveryAction::ProcessStateUnverified,
                    logical_state_before: instance.state,
                    logical_state_after: instance.state,
                    detail: Some(format!(
                        "persisted runtime ID is not a valid runtime UUID: {error}"
                    )),
                });
                continue;
            }
        };

        let record = match registry.get(runtime_uuid) {
            Ok(record) => record,
            Err(error) => {
                report.items.push(TenantRecoveryItem {
                    application_id: binding.application_id.to_string(),
                    tenant_id: binding.tenant_id.to_string(),
                    instance_id: binding.instance_id.to_string(),
                    runtime_vm_id: binding.runtime_vm_id,
                    runtime_action: RecoveryAction::ProcessStateUnverified,
                    logical_state_before: instance.state,
                    logical_state_after: instance.state,
                    detail: Some(format!("runtime registry record is unavailable: {error}")),
                });
                continue;
            }
        };

        let runtime_item = recover_one(registry, record).await?;
        let refreshed = registry
            .get(runtime_uuid)
            .context("reading runtime state after reconciliation")?;

        // A runtime process is not considered tenant-healthy unless its durable
        // cgroup identity, kernel limits, and process membership can be verified.
        let cgroup_binding = match store.get_instance_cgroup(binding.instance_id) {
            Ok(binding) => binding,
            Err(error) => {
                report.items.push(TenantRecoveryItem {
                    application_id: binding.application_id.to_string(),
                    tenant_id: binding.tenant_id.to_string(),
                    instance_id: binding.instance_id.to_string(),
                    runtime_vm_id: binding.runtime_vm_id,
                    runtime_action: RecoveryAction::ProcessStateUnverified,
                    logical_state_before: instance.state,
                    logical_state_after: instance.state,
                    detail: Some(format!("durable cgroup binding is unavailable: {error}")),
                });
                continue;
            }
        };
        let cgroup_check = (|| -> Result<(), String> {
            if cgroup_binding.instance_id != binding.instance_id
                || cgroup_binding.relative_path != binding.instance_id.to_string()
            {
                return Err("persisted cgroup identity does not match the tenant instance".into());
            }
            let expected = CgroupLimits {
                memory_max_bytes: cgroup_binding.memory_max_bytes,
                cpu_quota_micros: cgroup_binding.cpu_quota_micros,
                cpu_period_micros: cgroup_binding.cpu_period_micros,
                pids_max: cgroup_binding.pids_max,
            };
            // A stopped instance has no QEMU process to protect. Recreate or
            // reapply its durable limits before accepting readiness; cgroup v2
            // may expose a freshly recreated empty leaf with unlimited defaults.
            // Running instances are never reconfigured during recovery.
            let cgroup = if refreshed.status == VmStatus::Stopped
                && runtime_item.action == RecoveryAction::AlreadyHealthy
            {
                InstanceCgroup::create(
                    &cgroup_binding.root_path,
                    &cgroup_binding.relative_path,
                    expected,
                )
                .map_err(|error| {
                    format!(
                        "restoring persisted cgroup limits for stopped instance failed: {error:#}"
                    )
                })?
            } else {
                InstanceCgroup::open_existing(
                    &cgroup_binding.root_path,
                    &cgroup_binding.relative_path,
                )
                .map_err(|error| format!("opening persisted instance cgroup failed: {error:#}"))?
            };
            let actual = cgroup
                .limits()
                .map_err(|error| format!("reading enforced cgroup limits failed: {error:#}"))?;
            if actual != expected {
                return Err(format!(
                    "kernel cgroup limits differ from durable binding: expected {expected:?}, found {actual:?}"
                ));
            }
            if refreshed.status == VmStatus::Running {
                let pid_text = std::fs::read_to_string(&refreshed.pidfile)
                    .map_err(|error| format!("reading QEMU pidfile failed: {error}"))?;
                let pid: u32 = pid_text
                    .trim()
                    .parse()
                    .map_err(|error| format!("QEMU pidfile is invalid: {error}"))?;
                if !cgroup
                    .contains_pid(pid)
                    .map_err(|error| format!("checking QEMU cgroup membership failed: {error:#}"))?
                {
                    return Err(
                        "verified QEMU PID is not present in its persisted instance cgroup".into(),
                    );
                }
            } else if !cgroup
                .is_empty()
                .map_err(|error| format!("checking stopped cgroup emptiness failed: {error:#}"))?
            {
                return Err("instance cgroup still contains processes while runtime is not verified running".into());
            }
            Ok(())
        })();
        if let Err(detail) = cgroup_check {
            report.items.push(TenantRecoveryItem {
                application_id: binding.application_id.to_string(),
                tenant_id: binding.tenant_id.to_string(),
                instance_id: binding.instance_id.to_string(),
                runtime_vm_id: binding.runtime_vm_id,
                runtime_action: RecoveryAction::ProcessStateUnverified,
                logical_state_before: instance.state,
                logical_state_after: instance.state,
                detail: Some(format!("cgroup recovery verification failed: {detail}")),
            });
            continue;
        }
        let steps = logical_recovery_steps(instance.state, refreshed.status);

        let mut logical_state_after = instance.state;
        let mut detail = runtime_item.detail.clone();
        for next in steps {
            match store.transition_instance(
                binding.application_id,
                binding.tenant_id,
                binding.instance_id,
                next,
                detail.clone(),
            ) {
                Ok(updated) => logical_state_after = updated.state,
                Err(error) => {
                    detail = Some(format!(
                        "{}; logical instance transition to {:?} was not applied: {}",
                        detail.unwrap_or_default(),
                        next,
                        error
                    ));
                    break;
                }
            }
        }

        report.items.push(TenantRecoveryItem {
            application_id: binding.application_id.to_string(),
            tenant_id: binding.tenant_id.to_string(),
            instance_id: binding.instance_id.to_string(),
            runtime_vm_id: binding.runtime_vm_id,
            runtime_action: runtime_item.action,
            logical_state_before: instance.state,
            logical_state_after,
            detail,
        });
    }

    Ok(report)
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
            VmStatus::Starting | VmStatus::Running => {
                (Some(VmStatus::Failed), RecoveryAction::MarkedFailed)
            }
            VmStatus::Stopping => (Some(VmStatus::Stopped), RecoveryAction::MarkedStopped),
            _ => (None, RecoveryAction::AlreadyHealthy),
        };
        if let Some(next) = next {
            registry
                .transition(
                    record.config.vm.uuid,
                    next,
                    Some("recovery detected that the QEMU process is no longer running".into()),
                )
                .context("persisting recovered VM state")?;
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
                detail: Some(format!(
                    "QEMU process exists but QMP verification failed: {error}"
                )),
            });
        }
    };
    let guest_status = qmp.pointer("/return/status").and_then(Value::as_str);

    match previous_status {
        VmStatus::Starting if matches!(guest_status, Some("running" | "paused")) => {
            registry
                .transition(record.config.vm.uuid, VmStatus::Running, None)
                .context("promoting recovered VM to running")?;
            Ok(RecoveryItem {
                vm_id,
                previous_status,
                action: RecoveryAction::PromotedToRunning,
                detail: Some(format!(
                    "QMP reports guest status {}",
                    guest_status.unwrap()
                )),
            })
        }
        VmStatus::Running if matches!(guest_status, Some("running" | "paused")) => {
            Ok(RecoveryItem {
                vm_id,
                previous_status,
                action: RecoveryAction::AlreadyHealthy,
                detail: Some(format!(
                    "QMP reports guest status {}",
                    guest_status.unwrap()
                )),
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

fn logical_recovery_steps(logical: InstanceState, runtime: VmStatus) -> Vec<InstanceState> {
    match runtime {
        VmStatus::Running
            if matches!(logical, InstanceState::Starting | InstanceState::Recovering) =>
        {
            vec![InstanceState::Ready]
        }
        VmStatus::Stopped if logical == InstanceState::Stopping => vec![InstanceState::Stopped],
        VmStatus::Failed if logical == InstanceState::Ready => {
            vec![InstanceState::Recovering, InstanceState::Failed]
        }
        VmStatus::Failed
            if matches!(
                logical,
                InstanceState::Provisioning
                    | InstanceState::Starting
                    | InstanceState::Busy
                    | InstanceState::Recovering
            ) =>
        {
            vec![InstanceState::Failed]
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logical_recovery_only_applies_safe_lifecycle_repairs() {
        assert_eq!(
            logical_recovery_steps(InstanceState::Starting, VmStatus::Running),
            vec![InstanceState::Ready]
        );
        assert_eq!(
            logical_recovery_steps(InstanceState::Stopping, VmStatus::Stopped),
            vec![InstanceState::Stopped]
        );
        assert_eq!(
            logical_recovery_steps(InstanceState::Ready, VmStatus::Failed),
            vec![InstanceState::Recovering, InstanceState::Failed]
        );
        assert_eq!(
            logical_recovery_steps(InstanceState::Deleted, VmStatus::Running),
            Vec::<InstanceState>::new()
        );
        assert_eq!(
            logical_recovery_steps(InstanceState::Ready, VmStatus::Running),
            Vec::<InstanceState>::new()
        );
    }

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
