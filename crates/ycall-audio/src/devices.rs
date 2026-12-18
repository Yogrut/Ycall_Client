//! Device-list and device-name helpers (pure part, unit-tested on all
//! platforms; the cpal enumeration lives in the Windows backend).

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceList {
    pub inputs: Vec<String>,
    pub outputs: Vec<String>,
}

/// Resolve a requested device name against the enumerated names.
///
/// Exact match after trimming surrounding whitespace; `None`/empty request or
/// no match returns `None` (caller falls back to the default device).
pub fn resolve_device_index(names: &[String], requested: Option<&str>) -> Option<usize> {
    let requested = requested?.trim();
    if requested.is_empty() {
        return None;
    }
    names.iter().position(|name| name.trim() == requested)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names() -> Vec<String> {
        vec![
            "Microphone (Realtek(R) Audio)".to_owned(),
            "Headphones (Realtek(R) Audio)".to_owned(),
            "扬声器 (Realtek(R) Audio)".to_owned(),
        ]
    }

    #[test]
    fn resolves_exact_names_and_trims_whitespace() {
        let names = names();
        assert_eq!(
            resolve_device_index(&names, Some("Headphones (Realtek(R) Audio)")),
            Some(1)
        );
        assert_eq!(
            resolve_device_index(&names, Some("  扬声器 (Realtek(R) Audio)  ")),
            Some(2)
        );
    }

    #[test]
    fn missing_or_empty_request_returns_none_for_default_fallback() {
        let names = names();
        assert_eq!(resolve_device_index(&names, None), None);
        assert_eq!(resolve_device_index(&names, Some("")), None);
        assert_eq!(resolve_device_index(&names, Some("   ")), None);
        assert_eq!(resolve_device_index(&names, Some("No Such Device")), None);
        assert_eq!(
            resolve_device_index(&names, Some("headphones (realtek(r) audio)")),
            None,
            "matching is exact (case-sensitive)"
        );
    }

    #[test]
    fn empty_device_list_never_matches() {
        assert_eq!(resolve_device_index(&[], Some("anything")), None);
        assert_eq!(resolve_device_index(&[], None), None);
    }

    #[test]
    fn duplicate_names_resolve_to_the_first_match() {
        let names = vec!["Mic".to_owned(), "Mic".to_owned()];
        assert_eq!(resolve_device_index(&names, Some("Mic")), Some(0));
    }
}
