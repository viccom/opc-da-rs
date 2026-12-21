//! `IOPCBrowse`（OPC DA 3.0）的**纯逻辑**：元素枚举、continuation point 编解码、属性取值。
//!
//! 与 COM 解耦：本模块只产出 Rust 数据（`BrowseElement` / `PropValue`），由 `server.rs` 搬运
//! 进 `CoTaskMemAlloc` 内存。这样元素枚举/过滤/续点语义可以脱离 COM 单测。
//!
//! ## Continuation point 设计（无状态）
//!
//! 编码为 `"<item_id>\u{1f}<offset>"`：客户端把上次返回的串原样传回，服务端解析出"位置 +
//! 已返回条数"即可继续——不需要服务端会话表，也就没有租约/泄漏问题。分隔符用不可见的
//! U+001F，不会与 item id 冲突。

use windows::Win32::Foundation::{E_INVALIDARG, S_OK};
use windows::Win32::System::Variant::VARIANT;
use windows::core::HRESULT;

use crate::data_source::{DataSource, NsNode, NsOrganization, variant_i2, variant_i4};
use opc_da_client::bindings::da::{
    OPC_PROPERTY_ACCESS_RIGHTS, OPC_PROPERTY_DATATYPE, OPC_PROPERTY_QUALITY, OPC_PROPERTY_VALUE,
};

/// `VT_I2` / `VT_I4` 的原始值（属性 `vtDataType` 用）。
const VT_I2: u16 = 2;
/// 见 [`VT_I2`]。
const VT_I4: u16 = 3;

/// `OPC_BROWSE_FILTER_ALL`（branch + leaf）。语义上是"既非 BRANCHES 也非 ITEMS"的默认分支，
/// 没有显式比较点，保留供测试/文档引用。
#[allow(dead_code)]
pub const FILTER_ALL: i32 = 1;
/// `OPC_BROWSE_FILTER_BRANCHES`。
pub const FILTER_BRANCHES: i32 = 2;
/// `OPC_BROWSE_FILTER_ITEMS`。
pub const FILTER_ITEMS: i32 = 3;

/// continuation point 的分隔符（U+001F，不可见控制字符）。
const CP_SEP: char = '\u{1f}';

/// 一条 browse 元素。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowseElement {
    /// 相对名（hierarchical 下是末段；flat 下等于 full item id）。
    pub name: String,
    /// 完整 item id。
    pub item_id: String,
    /// 是否是分支（`OPC_BROWSE_HASCHILDREN`）。
    pub is_branch: bool,
}

/// 解析 continuation point → `(item_id, offset)`；格式非法返回 `None`。
#[must_use]
pub fn parse_continuation(cp: &str) -> Option<(&str, usize)> {
    let (id, offset) = cp.rsplit_once(CP_SEP)?;
    offset.parse::<usize>().ok().map(|n| (id, n))
}

/// 编码 continuation point。
#[must_use]
pub fn encode_continuation(item_id: &str, offset: usize) -> String {
    format!("{item_id}{CP_SEP}{offset}")
}

/// 列出一个位置下的 browse 元素（应用 browse filter 与名称子串过滤）。
///
/// `item_id` 为空 = 根；hierarchical 下按 `.` 分段定位。`name_filter` 为空 = 不过滤；
/// vendor filter 没有对应语义（本 server 无 vendor 专有元素），由调用方忽略。
#[must_use]
pub fn browse_elements(
    ds: &dyn DataSource,
    item_id: &str,
    filter: i32,
    name_filter: &str,
) -> Vec<BrowseElement> {
    let needle = name_filter.to_lowercase();
    let keep = |name: &str| needle.is_empty() || name.to_lowercase().contains(&needle);
    let want_branch = filter != FILTER_ITEMS;
    let want_leaf = filter != FILTER_BRANCHES;

    let mut out = Vec::new();
    if ds.query_organization() == NsOrganization::Hierarchical {
        let path: Vec<&str> = if item_id.is_empty() {
            Vec::new()
        } else {
            item_id.split('.').collect()
        };
        for node in ds.browse_branch(&path) {
            match node {
                NsNode::Branch { name, .. } => {
                    if want_branch && keep(name) {
                        let full = if path.is_empty() {
                            (*name).to_string()
                        } else {
                            format!("{}.{}", path.join("."), name)
                        };
                        out.push(BrowseElement {
                            name: (*name).to_string(),
                            item_id: full,
                            is_branch: true,
                        });
                    }
                }
                NsNode::Leaf { id } => {
                    let name = id.rsplit('.').next().unwrap_or("").to_string();
                    if want_leaf && keep(&name) {
                        out.push(BrowseElement {
                            name,
                            item_id: (*id).to_string(),
                            is_branch: false,
                        });
                    }
                }
            }
        }
    } else if want_leaf && item_id.is_empty() {
        // flat 命名空间：根位置（item_id 空）即全部叶子；指定某个 item id 时无子节点。
        // 分支过滤在 flat 下无元素。
        for id in ds.namespace().leaves() {
            if keep(id) {
                out.push(BrowseElement {
                    name: id.clone(),
                    item_id: id.clone(),
                    is_branch: false,
                });
            }
        }
    }
    out
}

/// 一条属性的取值（COM 无关形式；`value` 由搬运层搬进 COM 内存）。
#[derive(Debug)]
pub struct PropValue {
    /// 属性 id。
    pub id: u32,
    /// 属性值的 `VT_*`。
    pub vt: u16,
    /// 属性描述（人类可读）。
    pub description: &'static str,
    /// 属性值（`with_values = false` 时为 `VT_EMPTY`）。
    pub value: VARIANT,
    /// 该属性的状态（未知属性 id → `E_INVALIDARG`）。
    pub hr: HRESULT,
}

/// 本 server 内置的 4 个属性 id（`prop_ids` 为空时返回这 4 个）。
const BUILTIN_PROPERTY_IDS: [u32; 4] = [
    OPC_PROPERTY_DATATYPE,
    OPC_PROPERTY_VALUE,
    OPC_PROPERTY_QUALITY,
    OPC_PROPERTY_ACCESS_RIGHTS,
];

/// 计算 `item_id` 在 `prop_ids` 上的属性取值；`prop_ids` 为空 = 全部内置属性。
///
/// 顺序与 `prop_ids` 一致（空时为内置顺序）。`with_values = false` 时只返回元数据
/// （`value` 为 `VT_EMPTY`），对应 `IOPCBrowse` 的 `bReturnPropertyValues = FALSE`。
#[must_use]
pub fn property_values(
    ds: &dyn DataSource,
    item_id: &str,
    prop_ids: &[u32],
    with_values: bool,
) -> Vec<PropValue> {
    let Some(meta) = ds.item_meta(item_id) else {
        return Vec::new();
    };
    let ids: &[u32] = if prop_ids.is_empty() {
        &BUILTIN_PROPERTY_IDS
    } else {
        prop_ids
    };
    // 只在需要取值时读一次数据源。
    let (read_v, read_q) = if with_values {
        let (v, q, _) = ds.read(item_id);
        (v, q)
    } else {
        (VARIANT::default(), 0u16)
    };
    let rights = if meta.writable { 3i32 } else { 1 }; // readable=1 | writable=2
    ids.iter()
        .map(|&id| {
            let (vt, description, value, hr) = match id {
                OPC_PROPERTY_DATATYPE => (
                    VT_I2,
                    "Data type",
                    if with_values {
                        variant_i2(meta.data_type.0.cast_signed())
                    } else {
                        VARIANT::default()
                    },
                    S_OK,
                ),
                OPC_PROPERTY_VALUE => (meta.data_type.0, "Value", read_v.clone(), S_OK),
                OPC_PROPERTY_QUALITY => (
                    VT_I2,
                    "Quality",
                    if with_values {
                        variant_i2(read_q.cast_signed())
                    } else {
                        VARIANT::default()
                    },
                    S_OK,
                ),
                OPC_PROPERTY_ACCESS_RIGHTS => (
                    VT_I4,
                    "Access Rights",
                    if with_values {
                        variant_i4(rights)
                    } else {
                        VARIANT::default()
                    },
                    S_OK,
                ),
                _ => (0, "", VARIANT::default(), E_INVALIDARG),
            };
            PropValue {
                id,
                vt,
                description,
                value,
                hr,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data_source::SimDataSource;

    fn flat() -> SimDataSource {
        SimDataSource::new()
    }

    /// flat 命名空间：ALL/ITEMS 返回全部 4 个叶子，BRANCHES 为空；名称过滤生效。
    #[test]
    fn browse_elements_flat_filters() {
        let ds = flat();
        let all = browse_elements(&ds, "", FILTER_ALL, "");
        assert_eq!(all.len(), 4, "SimDataSource 4 个 leaf");
        assert!(all.iter().all(|e| !e.is_branch));
        let items = browse_elements(&ds, "", FILTER_ITEMS, "");
        assert_eq!(items.len(), 4);
        let branches = browse_elements(&ds, "", FILTER_BRANCHES, "");
        assert!(branches.is_empty(), "flat 命名空间无分支");
        let filtered = browse_elements(&ds, "", FILTER_ITEMS, "random");
        assert_eq!(filtered.len(), 2, "criteria=random 匹配 2 个");
        assert!(
            filtered
                .iter()
                .all(|e| e.name.to_lowercase().contains("random"))
        );
    }

    /// continuation point 编码/解析往返；非法格式返回 `None`。
    #[test]
    fn continuation_round_trip() {
        let cp = encode_continuation("plant0.line0", 7);
        let (id, offset) = parse_continuation(&cp).expect("解析续点");
        assert_eq!(id, "plant0.line0");
        assert_eq!(offset, 7);
        assert!(parse_continuation("no-separator").is_none());
        assert!(parse_continuation("id\u{1f}not-a-number").is_none());
    }

    /// 内置 4 属性：DATATYPE(VT_I2) / VALUE(canonical) / QUALITY(VT_I2) / ACCESS_RIGHTS(VT_I4)。
    #[test]
    fn property_values_returns_builtin_four() {
        let ds = flat();
        let props = property_values(&ds, "Random.Int4", &[], true);
        assert_eq!(props.len(), 4);
        assert_eq!(props[0].id, OPC_PROPERTY_DATATYPE);
        assert_eq!(props[0].vt, VT_I2);
        assert_eq!(props[1].id, OPC_PROPERTY_VALUE);
        assert_eq!(props[2].vt, VT_I2);
        assert_eq!(props[3].vt, VT_I4);
        assert!(props.iter().all(|p| p.hr.is_ok()), "已知 item 应全部 S_OK");
        // 不带值：仍返回 4 条元数据。
        assert_eq!(property_values(&ds, "Random.Int4", &[], false).len(), 4);
        // 未知 item → 空列表（调用方据此给 E_INVALIDARG）。
        assert!(property_values(&ds, "No.Such.Tag", &[], true).is_empty());
        // 未知属性 id → 该条 hr = E_INVALIDARG。
        let unknown = property_values(&ds, "Random.Int4", &[9999], true);
        assert_eq!(unknown.len(), 1);
        assert_eq!(unknown[0].hr, E_INVALIDARG);
    }

    /// A7：flat 命名空间对非空 item_id（叶子）返回空——叶子没有子节点。
    #[test]
    fn browse_elements_flat_nonempty_item_id_is_empty() {
        let ds = flat();
        assert!(browse_elements(&ds, "Random.Int4", FILTER_ALL, "").is_empty());
        assert!(browse_elements(&ds, "Random.Int4", FILTER_ITEMS, "").is_empty());
        assert_eq!(browse_elements(&ds, "", FILTER_ITEMS, "").len(), 4);
    }
}
