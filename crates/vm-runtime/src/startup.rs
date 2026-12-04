use anyhow::{Context, Result};
use vm_state::{Registry, TenancyStore};

use crate::recovery::{
    RecoveryReport, TenantRecoveryReport, recover_registry, recover_tenant_instances,
};

/// Startup is not ready until both runtime and tenant state reconciliation finish.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupReadiness {
    Ready,
    Blocked,
}

/// Evidence produced by the mandatory startup reconciliation phase.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupRecoveryReport {
    pub runtime: RecoveryReport,
    pub tenants: TenantRecoveryReport,
    pub readiness: StartupReadiness,
}

impl StartupRecoveryReport {
    pub fn unresolved(&self) -> usize {
        self.runtime.unresolved() + self.tenants.unresolved()
    }

    pub fn is_ready(&self) -> bool {
        self.readiness == StartupReadiness::Ready
    }
}

/// Run before exposing the service as ready or accepting provisioning/execution.
///
/// The caller must keep external readiness false while this future is running.
/// Any ambiguous runtime or tenant recovery outcome keeps readiness blocked.
/// This function does not start, stop, or kill virtual machines.
pub async fn reconcile_before_ready(
    registry: &Registry,
    tenancy: &TenancyStore,
) -> Result<StartupRecoveryReport> {
    let runtime = recover_registry(registry)
        .await
        .context("reconciling runtime registry during service startup")?;
    let tenants = recover_tenant_instances(tenancy, registry)
        .await
        .context("reconciling tenant instances during service startup")?;

    let readiness = if runtime.unresolved() == 0 && tenants.unresolved() == 0 {
        StartupReadiness::Ready
    } else {
        StartupReadiness::Blocked
    };

    Ok(StartupRecoveryReport {
        runtime,
        tenants,
        readiness,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recovery::{RecoveryAction, RecoveryItem, TenantRecoveryItem};
    use vm_core::InstanceState;
    use vm_state::VmStatus;

    #[test]
    fn readiness_is_blocked_when_runtime_recovery_is_ambiguous() {
        let report = StartupRecoveryReport {
            runtime: RecoveryReport {
                items: vec![RecoveryItem {
                    vm_id: "runtime-1".into(),
                    previous_status: VmStatus::Running,
                    action: RecoveryAction::ProcessStateUnverified,
                    detail: Some("QMP unavailable".into()),
                }],
            },
            tenants: TenantRecoveryReport::default(),
            readiness: StartupReadiness::Blocked,
        };
        assert!(!report.is_ready());
        assert_eq!(report.unresolved(), 1);
    }

    #[test]
    fn readiness_is_blocked_when_tenant_binding_cannot_be_verified() {
        let report = StartupRecoveryReport {
            runtime: RecoveryReport::default(),
            tenants: TenantRecoveryReport {
                items: vec![TenantRecoveryItem {
                    application_id: "app".into(),
                    tenant_id: "tenant".into(),
                    instance_id: "instance".into(),
                    runtime_vm_id: "invalid-id".into(),
                    runtime_action: RecoveryAction::ProcessStateUnverified,
                    logical_state_before: InstanceState::Starting,
                    logical_state_after: InstanceState::Starting,
                    detail: Some("invalid runtime ID".into()),
                }],
            },
            readiness: StartupReadiness::Blocked,
        };
        assert!(!report.is_ready());
        assert_eq!(report.unresolved(), 1);
    }

    #[test]
    fn empty_recovery_report_can_be_ready() {
        let report = StartupRecoveryReport {
            runtime: RecoveryReport::default(),
            tenants: TenantRecoveryReport::default(),
            readiness: StartupReadiness::Ready,
        };
        assert!(report.is_ready());
        assert_eq!(report.unresolved(), 0);
    }
}
