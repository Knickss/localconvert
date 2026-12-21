use std::sync::Arc;

use toolkit_core::engines::ConversionEngine;

/// Discovers optional desktop-only Tier 2 engines installed on the host machine.
///
/// Iteration 1 v0.1 relies exclusively on the portable Tier 1 `toolkit-core` engines,
/// so this intentionally returns an empty list until optional desktop adapters are added.
pub fn discover_desktop_engines() -> Vec<Arc<dyn ConversionEngine>> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_engines_stub_is_empty() {
        assert!(discover_desktop_engines().is_empty());
    }
}
