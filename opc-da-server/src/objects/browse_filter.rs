//! `BrowseOPCItemIDs` / `IOPCBrowse` 共用的名称过滤。
//!
//! OPC 客户端通常传 `*`（全部）或 `Random.*` 这类通配符；没有通配符时保留子串匹配，
//! 兼容按名称片段过滤的调用方。

/// 判断 `name` 是否匹配 `criteria`。
///
/// 含 `*` / `?` 时按通配符匹配（忽略 ASCII 大小写）；否则按子串匹配（忽略大小写）。
#[must_use]
pub fn matches(name: &str, criteria: &str) -> bool {
    if criteria.is_empty() {
        return true;
    }
    if criteria.contains('*') || criteria.contains('?') {
        wildcard_matches(name, criteria)
    } else {
        name.to_lowercase().contains(&criteria.to_lowercase())
    }
}

/// `*`（任意长度）和 `?`（单个字符）通配符匹配，忽略 ASCII 大小写。
///
/// 用一维 DP：`ok[i]` 表示 pattern 前缀能匹配 text 前 `i` 个字符。item id 为 ASCII，
/// 因此只折叠 ASCII 大小写，不改变非 ASCII 字符。
fn wildcard_matches(text: &str, pattern: &str) -> bool {
    let text: Vec<char> = text.chars().map(|c| c.to_ascii_lowercase()).collect();
    let pattern: Vec<char> = pattern.chars().map(|c| c.to_ascii_lowercase()).collect();
    let mut ok = vec![false; text.len() + 1];
    ok[0] = true;
    for p in pattern {
        if p == '*' {
            // 星号可以吞掉任意数量字符：ok[i] = ok[i] || ok[i-1]。
            for i in 1..=text.len() {
                ok[i] = ok[i] || ok[i - 1];
            }
        } else {
            for i in (1..=text.len()).rev() {
                ok[i] = ok[i - 1] && (p == '?' || p == text[i - 1]);
            }
            ok[0] = false;
        }
    }
    ok[text.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn star_matches_all() {
        assert!(matches("Random.Int4", "*"));
        assert!(matches("", "*"));
        assert!(!matches("Random.Int4", "?"));
    }

    #[test]
    fn wildcard_is_case_insensitive() {
        assert!(matches("Random.Int4", "random.*"));
        assert!(matches("Random.Int4", "?ANDOM.int?"));
        assert!(!matches("Random.Int4", "random.real*"));
    }

    #[test]
    fn wildcard_matches_whole_name() {
        assert!(!matches("Random.Int4", "andom.*"));
        assert!(matches("Random.Int4", "*Int4"));
        assert!(matches("Random.Int4", "*.*"));
    }

    #[test]
    fn no_wildcard_keeps_substring_semantics() {
        assert!(matches("Random.Int4", "random"));
        assert!(matches("Random.Int4", "DOM.int"));
        assert!(!matches("Random.Int4", "real"));
    }

    #[test]
    fn empty_criteria_matches_all() {
        assert!(matches("anything", ""));
    }
}
