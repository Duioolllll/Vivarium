//! Standalone supervisor for embedders that cannot re-exec their own binary.

fn main() -> Result<(), vivarium_core::PlatformError> {
    vivarium_sys::pane_entrypoint().unwrap_or_else(|| {
        Err(vivarium_core::PlatformError::Other(
            "expected an internal pane request".into(),
        ))
    })
}
