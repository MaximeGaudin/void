//! What a connection may do on its service, for the health checks: a token can
//! be valid and still lack a permission, which only shows when the feature that
//! needs it fails, or silently returns nothing.

/// A permission (OAuth scope) void uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Permission {
    pub name: &'static str,
    /// What it is for, after "to": "download shared files".
    pub purpose: &'static str,
}

/// Shorthand for the tables of the connectors.
pub const fn permission(name: &'static str, purpose: &'static str) -> Permission {
    Permission { name, purpose }
}

/// The warning for those of `needed` that are not granted; `None` when all are.
/// `fix` tells the user what to do.
pub fn missing_warning<'a>(
    needed: impl IntoIterator<Item = &'a Permission>,
    is_granted: impl Fn(&str) -> bool,
    fix: &str,
) -> Option<String> {
    let missing: Vec<String> = needed
        .into_iter()
        .filter(|p| !is_granted(p.name))
        .map(|p| format!("`{}` (to {})", p.name, p.purpose))
        .collect();
    let plural = if missing.len() == 1 { "" } else { "s" };
    (!missing.is_empty()).then(|| {
        format!(
            "{} missing permission{plural}: {}. {fix}",
            missing.len(),
            missing.join(", ")
        )
    })
}

/// The scopes of a list separated by spaces or commas.
pub fn split_scopes(scopes: &str) -> Vec<String> {
    scopes
        .split([' ', ','])
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_is_missing_is_named_with_its_purpose() {
        let needed = [permission("a:read", "read"), permission("b:write", "send")];
        let warning = |granted: &str| {
            let granted = split_scopes(granted);
            missing_warning(&needed, |s| granted.iter().any(|g| g == s), "Fix it.")
        };
        assert_eq!(warning("b:write, a:read"), None);
        assert_eq!(
            warning("a:read").unwrap(),
            "1 missing permission: `b:write` (to send). Fix it."
        );
        assert!(warning("").unwrap().starts_with("2 missing permissions: "));
    }
}
