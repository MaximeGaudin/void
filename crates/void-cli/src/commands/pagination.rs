use crate::output::PaginationMeta;

/// Default page size of `inbox`, `conversations` and `search`.
pub const DEFAULT_LIMIT: i64 = 50;
/// Default page size of `messages`.
pub const DEFAULT_MESSAGES_LIMIT: i64 = 100;
/// Default page size of `contacts` and `channels`.
pub const DEFAULT_DIRECTORY_LIMIT: i64 = 100;

/// serde defaults of the read commands' parameters (the MCP tools
/// deserialize the same structs the CLI parses, CLI-23).
pub fn default_limit() -> i64 {
    DEFAULT_LIMIT
}
pub fn default_messages_limit() -> i64 {
    DEFAULT_MESSAGES_LIMIT
}
pub fn default_directory_limit() -> i64 {
    DEFAULT_DIRECTORY_LIMIT
}
pub fn default_page() -> i64 {
    1
}

/// Largest page size (`-n` / `--limit`) the command line accepts.
pub const MAX_PAGE_SIZE: i64 = 10_000;

/// clap `value_parser` for `-n` / `--limit`: 1 to [`MAX_PAGE_SIZE`].
pub fn limit_arg(s: &str) -> Result<i64, String> {
    let n: i64 = s
        .trim()
        .parse()
        .map_err(|_| format!("'{s}' is not a number"))?;
    if !(1..=MAX_PAGE_SIZE).contains(&n) {
        return Err(format!("must be between 1 and {MAX_PAGE_SIZE}"));
    }
    Ok(n)
}

/// clap `value_parser` for `--page`: 1 or more.
pub fn page_arg(s: &str) -> Result<i64, String> {
    let n: i64 = s
        .trim()
        .parse()
        .map_err(|_| format!("'{s}' is not a number"))?;
    if n < 1 {
        return Err("must be 1 or more".into());
    }
    Ok(n)
}

pub fn parse_page(size: i64, page: i64) -> anyhow::Result<i64> {
    if size <= 0 {
        anyhow::bail!("--size must be greater than 0");
    }
    if page <= 0 {
        anyhow::bail!("--page must be greater than 0");
    }
    (page - 1)
        .checked_mul(size)
        .ok_or_else(|| anyhow::anyhow!("pagination overflow for page={page} size={size}"))
}

pub fn build_meta(current_page: i64, page_size: i64, total_elements: i64) -> PaginationMeta {
    let total_pages = if total_elements <= 0 {
        0
    } else {
        // Not `(total + size - 1) / size`, which overflows on a huge size.
        let size = page_size.max(1);
        total_elements / size + i64::from(total_elements % size != 0)
    };
    PaginationMeta {
        current_page,
        page_size,
        total_elements,
        total_pages,
        has_more: current_page < total_pages,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_page_first_page_zero_offset() {
        assert_eq!(parse_page(10, 1).unwrap(), 0);
    }

    #[test]
    fn parse_page_second_page_offset() {
        assert_eq!(parse_page(10, 2).unwrap(), 10);
    }

    #[test]
    fn parse_page_rejects_non_positive_size() {
        let err = parse_page(0, 1).unwrap_err();
        assert!(err.to_string().contains("size"));
        let err = parse_page(-5, 1).unwrap_err();
        assert!(err.to_string().contains("size"));
    }

    #[test]
    fn parse_page_rejects_non_positive_page() {
        let err = parse_page(10, 0).unwrap_err();
        assert!(err.to_string().contains("page"));
        let err = parse_page(10, -1).unwrap_err();
        assert!(err.to_string().contains("page"));
    }

    #[test]
    fn parse_page_overflow() {
        let err = parse_page(i64::MAX, 3).unwrap_err();
        assert!(err.to_string().contains("overflow"), "{err}");
    }

    /// Largest `-n` / `--limit` accepted on the command line.
    #[test]
    fn build_meta_does_not_overflow_on_huge_page_sizes() {
        let m = build_meta(1, i64::MAX, 3);
        assert_eq!(m.total_pages, 1);
        assert!(!m.has_more);
    }

    #[test]
    fn build_meta_zero_total() {
        let m = build_meta(1, 50, 0);
        assert_eq!(m.total_pages, 0);
        assert_eq!(m.total_elements, 0);
    }

    #[test]
    fn build_meta_negative_total_treated_as_empty() {
        let m = build_meta(1, 50, -3);
        assert_eq!(m.total_pages, 0);
    }

    #[test]
    fn build_meta_exact_page_boundary() {
        let m = build_meta(2, 10, 100);
        assert_eq!(m.total_pages, 10);
    }

    #[test]
    fn build_meta_partial_last_page() {
        let m = build_meta(1, 10, 95);
        assert_eq!(m.total_pages, 10);
    }

    #[test]
    fn build_meta_has_more_until_last_page() {
        assert!(build_meta(1, 50, 1551).has_more);
        assert!(build_meta(31, 50, 1551).has_more);
        assert!(!build_meta(32, 50, 1551).has_more);
        assert!(!build_meta(40, 50, 1551).has_more);
        assert!(!build_meta(1, 50, 0).has_more);
    }
}
