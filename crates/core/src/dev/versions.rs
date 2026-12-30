//! Semantic-style version parsing shared across versioned tool and cache detectors.

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct VersionKey {
    pub(super) nums: Vec<u64>,
    pub(super) is_release: bool,
    pub(super) pre: String,
}

pub(super) fn parse_version_key(name: &str) -> Option<VersionKey> {
    let trimmed = name
        .strip_prefix('v')
        .or_else(|| name.strip_prefix('V'))
        .unwrap_or(name);
    let (core, pre) = match trimmed.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (trimmed, None),
    };
    let mut nums = Vec::new();
    for part in core.split('.') {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        nums.push(part.parse::<u64>().ok()?);
    }
    if nums.is_empty() {
        return None;
    }
    Some(VersionKey {
        nums,
        is_release: pre.is_none(),
        pre: pre.unwrap_or("").to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_orders_versions() {
        let v1_0_2 = parse_version_key("1.0.2").unwrap();
        let v1_0_10 = parse_version_key("v1.0.10").unwrap();
        let v2_pre = parse_version_key("2.0.0-rc.1").unwrap();
        let v2_rel = parse_version_key("V2.0.0").unwrap();

        assert!(v1_0_2 < v1_0_10);
        assert!(v1_0_10 < v2_pre);
        assert!(v2_pre < v2_rel);
        assert_eq!(v2_rel.nums, vec![2, 0, 0]);
        assert!(parse_version_key("").is_none());
        assert!(parse_version_key("latest").is_none());
        assert!(parse_version_key("1..2").is_none());
    }
}
