//! Core-side backend contract (D71 verification ①): core admission
//! runs over `CorePlatformAdapter<FakeBackend>` with no host access.

use vivarium_core::admission::{Admission, AdmissionSample};
use vivarium_core::config::AdmissionConfig;
use vivarium_core::runtime_model::{
    check_platform_capabilities, CapabilityStatus, Placement, PlatformCapability,
    PlatformFeature,
};
use vivarium_core::{Metric, Platform};
use vivarium_sys::backend::adapter::CorePlatformAdapter;
use vivarium_sys::backend::fake::{FakeBackend, PressureField};
use vivarium_sys::backend::{DomainId, PlatformBackend, ResourceDomainBackend};

fn sample(adapter: &CorePlatformAdapter<FakeBackend>) -> AdmissionSample {
    AdmissionSample::from_domains(
        adapter.host_memory().unwrap(),
        adapter.admission_domains(),
    )
}

#[test]
fn psi_only_unavailable_domain_is_still_decidable() {
    let fake = FakeBackend::new();
    fake.set_domain_unavailable(&DomainId("/fake.slice".to_owned()), PressureField::Psi);
    let adapter = CorePlatformAdapter::from_backend(fake);
    let mut sample = sample(&adapter);
    sample.memory_psi = Metric::Unavailable;
    let admission = Admission::new(AdmissionConfig::default());
    let decision = admission.check_memory(&sample, Some(64 * 1024 * 1024));
    assert!(decision.fits(), "PSI-only unavailable must still admit");
}

#[test]
fn usage_unavailable_domain_refuses_admission() {
    let fake = FakeBackend::new();
    fake.set_domain_unavailable(&DomainId("/fake.slice".to_owned()), PressureField::Usage);
    let adapter = CorePlatformAdapter::from_backend(fake);
    let sample = sample(&adapter);
    assert!(sample.domain_metrics_unavailable());
    let admission = Admission::new(AdmissionConfig::default());
    let decision = admission.check_memory(&sample, Some(64 * 1024 * 1024));
    assert!(!decision.fits(), "usage-unavailable domain must refuse");
}

#[test]
fn missing_capability_produces_platform_capability_missing() {
    let fake = FakeBackend::new();
    fake.set_capability(
        PlatformCapability::HardMemoryLimit,
        CapabilityStatus::Unsupported,
    );
    let caps = fake.resources().capabilities().platform;
    let err = check_platform_capabilities(&caps, Placement::Standalone, PlatformFeature::HardLimit)
        .unwrap_err();
    let codes: Vec<String> = err.iter().map(|d| d.code()).collect();
    assert!(
        codes.contains(&"platform_capability_missing:hard_memory_limit".to_owned()),
        "expected capability diagnostic, got {codes:?}"
    );
}
