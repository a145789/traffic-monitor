#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Version(u32, u32, u32);

pub(super) fn compare_versions(current: &str, latest: &str) -> bool {
    match (parse_version(current), parse_version(latest)) {
        (Some(current), Some(latest)) => latest > current,
        _ => false,
    }
}

fn parse_version(value: &str) -> Option<Version> {
    // 仅接受严格 `major.minor.patch` 纯数字：任何含 `-` 的后缀都会使对应
    // 数字段解析失败，从而走统一的“版本号格式不正确”错误路径。
    let mut parts = value.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    parts
        .next()
        .is_none()
        .then_some(Version(major, minor, patch))
}

/// 解析为 `(version, 大写 SHA-256 hex)`。
pub(super) fn parse_update_metadata(text: &str) -> Result<(String, String), String> {
    let mut lines = text.lines().map(str::trim);
    let (Some(version_line), Some(hash_line), None) = (lines.next(), lines.next(), lines.next())
    else {
        return Err("版本文件必须恰好包含版本号和 SHA-256 两行".to_string());
    };

    if parse_version(version_line).is_none() {
        return Err("版本号格式不正确，必须为 major.minor.patch".to_string());
    }

    if hash_line.len() != 64 || !hash_line.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("SHA-256 必须是 64 位十六进制字符串".to_string());
    }

    Ok((version_line.to_string(), hash_line.to_ascii_uppercase()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_compare_versions() {
        assert!(compare_versions("0.4.2", "0.4.3"));
        assert!(!compare_versions("0.4.3", "0.4.2"));
        assert!(!compare_versions("0.4.2", "0.4.2"));
        assert!(compare_versions("0.3.9", "0.4.0"));
        assert!(compare_versions("0.4.2", "1.0.0"));
        assert!(!compare_versions("1.0.0", "0.4.2"));
    }

    #[test]
    fn test_parse_version_valid() {
        assert_eq!(parse_version("0.4.2"), Some(Version(0, 4, 2)));
        assert_eq!(parse_version("1.0.0"), Some(Version(1, 0, 0)));
    }

    #[test]
    fn test_parse_version_rejects_invalid() {
        assert_eq!(parse_version("0.4"), None);
        assert_eq!(parse_version("1.2.3.4"), None);
        assert_eq!(parse_version("invalid"), None);
        assert_eq!(parse_version("1.x.3"), None);
        assert_eq!(parse_version("1..3"), None);
        assert_eq!(parse_version("1.2.3-nightly"), None);
    }

    #[test]
    fn test_parse_update_metadata_valid() {
        let text = "1.2.3\nB94D27B9934D3E08A52E52D7DA7DABFAC484EFE37A5380EE9088F7ACE2EFCDE9\n";
        let (version, hash) = parse_update_metadata(text).unwrap();
        assert_eq!(version, "1.2.3");
        assert_eq!(
            hash,
            "B94D27B9934D3E08A52E52D7DA7DABFAC484EFE37A5380EE9088F7ACE2EFCDE9"
        );
    }

    #[test]
    fn test_parse_update_metadata_lowercases_hash_to_upper() {
        let lower = "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9";
        let (_, hash) = parse_update_metadata(&format!("0.1.0\n{lower}")).unwrap();
        assert_eq!(hash, lower.to_ascii_uppercase());
    }

    #[test]
    fn test_parse_update_metadata_rejects_wrong_line_count() {
        assert!(parse_update_metadata("").is_err());
        assert!(parse_update_metadata("1.2.3").is_err());
        assert!(
            parse_update_metadata(
                "1.2.3\nB94D27B9934D3E08A52E52D7DA7DABFAC484EFE37A5380EE9088F7ACE2EFCDE9\nextra\n"
            )
            .is_err()
        );
        assert!(parse_update_metadata("1.2.3\nhash\n\n").is_err());
    }

    #[test]
    fn test_parse_update_metadata_rejects_bad_version_format() {
        let good = "B94D27B9934D3E08A52E52D7DA7DABFAC484EFE37A5380EE9088F7ACE2EFCDE9";
        assert!(parse_update_metadata(&format!("1.2.3-nightly\n{good}")).is_err());
        assert!(parse_update_metadata(&format!("invalid\n{good}")).is_err());
    }

    #[test]
    fn test_parse_update_metadata_rejects_bad_hash() {
        assert!(parse_update_metadata("1.2.3\nABCD").is_err());
        assert!(
            parse_update_metadata(
                "1.2.3\nB94D27B9934D3E08A52E52D7DA7DABFAC484EFE37A5380EE9088F7ACE2EFCDE"
            )
            .is_err()
        );
        assert!(
            parse_update_metadata(
                "1.2.3\nB94D27B9934D3E08A52E52D7DA7DABFAC484EFE37A5380EE9088F7ACE2EFCDE9AA"
            )
            .is_err()
        );
        assert!(
            parse_update_metadata(
                "1.2.3\nZ94D27B9934D3E08A52E52D7DA7DABFAC484EFE37A5380EE9088F7ACE2EFCDE9"
            )
            .is_err()
        );
        assert!(
            parse_update_metadata(
                "1.2.3\nB94D27B9934D3E08A52E52D7DA7DABFAC484EFE37A5380EE908 F7ACE2EFCDE9"
            )
            .is_err()
        );
    }

    #[test]
    fn test_parse_update_metadata_trims_whitespace() {
        let text =
            "  1.2.3  \n  B94D27B9934D3E08A52E52D7DA7DABFAC484EFE37A5380EE9088F7ACE2EFCDE9  ";
        let (version, _) = parse_update_metadata(text).unwrap();
        assert_eq!(version, "1.2.3");
    }
}
