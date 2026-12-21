//! `SimDataSource`——实现 `DataSource` trait，按类型表 + count 产生 tag。
//!
//! 镜像 Matrikon.OPC.Simulation 的标签集规模（`count` 个每类型 + 1 单例
//! `_System.Time`）。`read` 按 `TagKind` 分流：`Counter`/`Register` 读原子寄存器，
//! 其余走 `waveform::value` + 按 `dtype` 包 VARIANT。`write` 仅对可写的
//! `Counter`/`Register` 放行（`S_OK`），未知/只读返 `E_ACCESSDENIED`，类型不符
//! 返 `E_INVALIDARG`。可写 tag 支持 `IOPCSyncIO2::WriteVQT` 的 quality/timestamp
//! 覆盖（`write` 会清掉覆盖，回落 GOOD + 当前时间）。

use std::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::time::Instant;

use opc_da_server::data_source::{
    DataSource, ItemMeta, NamespaceTree, NsOrganization, OPC_QUALITY_BAD, OPC_QUALITY_GOOD,
    now_filetime, variant_as_i4, variant_bool, variant_i4, variant_r8,
};
use windows::Win32::Foundation::{E_ACCESSDENIED, E_INVALIDARG, FILETIME, S_OK};
use windows::Win32::System::Variant::{VARENUM, VARIANT, VT_BOOL, VT_I4, VT_R8};
use windows::core::HRESULT;

use crate::tags::{TYPES, build_namespace_tree, expand_ids};
use crate::waveform::{self, TagKind};

/// `WriteSlot::quality` 未指定覆盖的哨兵（quality 是 u16，实际值 < 0x1_0000）。
const UNSPECIFIED_QUALITY: u32 = u32::MAX;
/// `WriteSlot::timestamp` 未指定覆盖的哨兵（当前时代的 FILETIME 远小于 u64::MAX）。
const UNSPECIFIED_TIMESTAMP: u64 = u64::MAX;

/// `FILETIME` → 64 位 intervals（低 32 位在前）。
fn filetime_to_u64(ft: FILETIME) -> u64 {
    (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime)
}

/// 64 位 intervals → `FILETIME`（filetime_to_u64 的逆）。
fn u64_to_filetime(v: u64) -> FILETIME {
    FILETIME {
        dwLowDateTime: u32::try_from(v & 0xFFFF_FFFF).unwrap_or(u32::MAX),
        dwHighDateTime: u32::try_from(v >> 32).unwrap_or(u32::MAX),
    }
}

/// 可写 tag 的存储：值 + 可选的 VQT 覆盖（quality / timestamp）。
struct WriteSlot {
    value: AtomicI32,
    /// 低 16 位为 quality；[`UNSPECIFIED_QUALITY`] = 未指定。
    quality: AtomicU32,
    /// FILETIME 64 位 intervals；[`UNSPECIFIED_TIMESTAMP`] = 未指定。
    timestamp: AtomicU64,
}

impl WriteSlot {
    fn new() -> Self {
        Self {
            value: AtomicI32::new(0),
            quality: AtomicU32::new(UNSPECIFIED_QUALITY),
            timestamp: AtomicU64::new(UNSPECIFIED_TIMESTAMP),
        }
    }

    /// 写值并整体重置 VQT 覆盖：`None` 的字段回落数据源默认（GOOD / 当前时间）。
    fn store(&self, value: i32, quality: Option<u16>, timestamp: Option<FILETIME>) {
        self.value.store(value, Ordering::Relaxed);
        self.quality.store(
            quality.map_or(UNSPECIFIED_QUALITY, u32::from),
            Ordering::Relaxed,
        );
        self.timestamp.store(
            timestamp.map_or(UNSPECIFIED_TIMESTAMP, filetime_to_u64),
            Ordering::Relaxed,
        );
    }

    /// 读值 + 生效的 (quality, timestamp)：有覆盖用覆盖，否则回落默认。
    fn read(&self, now: FILETIME) -> (VARIANT, u16, FILETIME) {
        let quality = match self.quality.load(Ordering::Relaxed) {
            UNSPECIFIED_QUALITY => OPC_QUALITY_GOOD,
            raw => u16::try_from(raw).unwrap_or(OPC_QUALITY_GOOD),
        };
        let timestamp = match self.timestamp.load(Ordering::Relaxed) {
            UNSPECIFIED_TIMESTAMP => now,
            raw => u64_to_filetime(raw),
        };
        (
            variant_i4(self.value.load(Ordering::Relaxed)),
            quality,
            timestamp,
        )
    }
}

/// 仿真数据源——按 `TYPES` 表 + `count` 展开的 hierarchical tag 集。
pub struct SimDataSource {
    ns: NamespaceTree,
    start: Instant,
    count: usize,
    counter_regs: Vec<WriteSlot>,
    write_regs: Vec<WriteSlot>,
}

impl SimDataSource {
    /// 新建：`count` 个每类型 + 1 单例 `_System.Time`。
    #[must_use]
    pub fn new(count: usize) -> Self {
        let ids = expand_ids(count);
        let root = build_namespace_tree(&ids);
        let ns = NamespaceTree::from_tree(root);
        Self {
            ns,
            start: Instant::now(),
            count,
            counter_regs: vec_with_slots(count),
            write_regs: vec_with_slots(count),
        }
    }

    /// 解析 item_id 并做实例序号范围校验；未知 id / 越界 index → `None`。
    fn lookup(&self, item_id: &str) -> Option<(usize, usize)> {
        let (ti, idx) = parse_item(item_id)?;
        let t = &TYPES[ti];
        if t.singleton || idx < self.count {
            Some((ti, idx))
        } else {
            None
        }
    }
}

/// 解析 item_id → `(type_index, instance_index)`；未知格式返 `None`（不校验 count 范围）。
///
/// 拆为自由函数（不取 `&self`）——纯查 `TYPES` 表，与实例状态无关；范围校验在
/// `SimDataSource::lookup`。
fn parse_item(item_id: &str) -> Option<(usize, usize)> {
    for (ti, t) in TYPES.iter().enumerate() {
        if t.singleton && item_id == t.prefix {
            return Some((ti, 0));
        }
        if !t.singleton
            && let Some(rest) = item_id.strip_prefix(t.prefix)
            && let Some(num_str) = rest.strip_prefix('.')
            && is_canonical_index(num_str)
            && let Ok(idx) = num_str.parse::<usize>()
        {
            return Some((ti, idx));
        }
    }
    None
}

/// 仅接受规范十进制序号（无前导 `+`/`-`/`0`、无空白），与命名空间生成的 `.{i}` 一致。
fn is_canonical_index(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty() && b.iter().all(u8::is_ascii_digit) && (b[0] != b'0' || b.len() == 1)
}

/// 构造 `count` 个初值 0 / 无 VQT 覆盖的 `WriteSlot`。
fn vec_with_slots(count: usize) -> Vec<WriteSlot> {
    (0..count).map(|_| WriteSlot::new()).collect()
}

/// 按 canonical VARENUM 把波形 f64 包成 VARIANT（未知类型回落 `VT_EMPTY`）。
#[allow(clippy::cast_possible_truncation)] // 只有 Int4 波形走 VT_I4 分支（RandomInt4 值域 0..=100），截断安全。
fn variant_for_dtype(dtype: VARENUM, raw: f64) -> VARIANT {
    if dtype == VT_I4 {
        variant_i4(raw as i32)
    } else if dtype == VT_R8 {
        variant_r8(raw)
    } else if dtype == VT_BOOL {
        variant_bool(raw != 0.0)
    } else {
        VARIANT::default()
    }
}

impl DataSource for SimDataSource {
    fn namespace(&self) -> &NamespaceTree {
        &self.ns
    }

    fn read(&self, item_id: &str) -> (VARIANT, u16, FILETIME) {
        let ts = now_filetime();
        // 未知 item / 越界 index → 不存在 → BAD（OPC DA 语义：不存在的 item 读返 BAD）。
        let Some((ti, idx)) = self.lookup(item_id) else {
            return (VARIANT::default(), OPC_QUALITY_BAD, ts);
        };
        let t = &TYPES[ti];
        let elapsed_secs = self.start.elapsed().as_secs();
        match t.kind {
            TagKind::Counter => self.counter_regs.get(idx).map_or_else(
                || (variant_i4(0), OPC_QUALITY_GOOD, ts),
                |slot| slot.read(ts),
            ),
            TagKind::Register => self.write_regs.get(idx).map_or_else(
                || (variant_i4(0), OPC_QUALITY_GOOD, ts),
                |slot| slot.read(ts),
            ),
            _ => {
                let raw = waveform::value(t.kind, idx as u64, elapsed_secs);
                (variant_for_dtype(t.dtype, raw), OPC_QUALITY_GOOD, ts)
            }
        }
    }

    /// 简单写值：清除该 tag 之前的 VQT 覆盖（回落 GOOD + 当前时间）。
    fn write(&self, item_id: &str, value: &VARIANT) -> HRESULT {
        self.write_vqt(item_id, value, None, None)
    }

    /// 写值 + 可选 quality/timestamp 覆盖（`IOPCSyncIO2::WriteVQT`）。
    ///
    /// 值按原样存储（EU range 仅用于订阅 deadband，不截断/拒绝）；未知/只读 tag →
    /// `E_ACCESSDENIED`，类型不符/越界 → `E_INVALIDARG`。`None` 字段回落默认
    /// （GOOD / 当前时间），不保留旧覆盖。
    fn write_vqt(
        &self,
        item_id: &str,
        value: &VARIANT,
        quality: Option<u16>,
        timestamp: Option<FILETIME>,
    ) -> HRESULT {
        let Some((ti, idx)) = self.lookup(item_id) else {
            return E_ACCESSDENIED;
        };
        let t = &TYPES[ti];
        if !t.writable {
            return E_ACCESSDENIED;
        }
        let Some(v) = variant_as_i4(value) else {
            return E_INVALIDARG;
        };
        let regs = match t.kind {
            TagKind::Counter => &self.counter_regs,
            TagKind::Register => &self.write_regs,
            _ => return E_ACCESSDENIED,
        };
        let Some(slot) = regs.get(idx) else {
            return E_INVALIDARG;
        };
        slot.store(v, quality, timestamp);
        S_OK
    }

    fn item_meta(&self, item_id: &str) -> Option<ItemMeta> {
        let (ti, _) = self.lookup(item_id)?;
        let t = &TYPES[ti];
        Some(ItemMeta {
            data_type: t.dtype,
            writable: t.writable,
            description: Some("Simulated tag"),
            eu_units: None,
            scan_rate_ms: Some(1000),
        })
    }

    fn item_range(&self, item_id: &str) -> Option<(f64, f64)> {
        let (ti, _) = self.lookup(item_id)?;
        TYPES[ti].range
    }

    fn query_organization(&self) -> NsOrganization {
        NsOrganization::Hierarchical
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opc_da_server::data_source::{variant_as_i4, variant_i4, variant_r8};

    #[test]
    fn namespace_size_and_org() {
        let ds = SimDataSource::new(5);
        assert_eq!(ds.namespace().leaves().len(), 8 * 5 + 1, "41 tag");
        assert_eq!(
            ds.query_organization(),
            opc_da_server::data_source::NsOrganization::Hierarchical
        );
    }

    #[test]
    fn read_random_int4_is_good_vt_i4() {
        let ds = SimDataSource::new(5);
        let (v, q, _ts) = ds.read("Random.Int4.0");
        assert_eq!(q, OPC_QUALITY_GOOD);
        assert_eq!(vt_of(&v), VT_I4);
        // 值域断言（规则 7：验证意图）——Random.Int4 声明 range 0..=100。
        let iv = variant_as_i4(&v).unwrap_or(-1);
        assert!(
            (0..=100).contains(&iv),
            "Random.Int4 值域 [0,100]，实际 {iv}"
        );
    }

    #[test]
    fn read_random_real8_is_vt_r8_with_centi_values() {
        let ds = SimDataSource::new(5);
        let mut saw_fractional = false;
        for i in 0..5 {
            let id = format!("Random.Real8.{i}");
            let (v, q, _ts) = ds.read(&id);
            assert_eq!(q, OPC_QUALITY_GOOD);
            assert_eq!(vt_of(&v), VT_R8);
            let val = variant_as_r8(&v).expect("Random.Real8 应 VT_R8");
            assert!(
                (0.0..=100.0).contains(&val),
                "{id} 值域 [0,100]，实际 {val}"
            );
            if val.fract() != 0.0 {
                saw_fractional = true;
            }
        }
        assert!(saw_fractional, "Random.Real8 应保留两位小数（非整数值）");
    }

    #[test]
    fn read_altbool_is_vt_bool() {
        let ds = SimDataSource::new(5);
        let (v, q, _) = ds.read("AltBool.Bool.0");
        assert_eq!(q, OPC_QUALITY_GOOD);
        assert_eq!(vt_of(&v), VT_BOOL);
    }

    #[test]
    fn read_system_time_singleton() {
        let ds = SimDataSource::new(5);
        let (v, q, _) = ds.read("_System.Time");
        assert_eq!(q, OPC_QUALITY_GOOD);
        assert_eq!(vt_of(&v), VT_R8);
    }

    /// Square 波形：VT_R8 + 值只能是 0.0 或 100.0（方波两态）。
    #[test]
    #[allow(clippy::float_cmp)] // Square 输出 0.0/100.0 为 bit 级精确（无浮点运算误差），== 比较 OK
    fn read_square_real8_is_vt_r8() {
        let ds = SimDataSource::new(5);
        let (v, q, _) = ds.read("Square.Real8.0");
        assert_eq!(q, OPC_QUALITY_GOOD);
        assert_eq!(vt_of(&v), VT_R8);
        let val = variant_as_r8(&v).expect("Square.Real8 应 VT_R8");
        assert!(
            val == 0.0 || val == 100.0,
            "Square 应 ∈ {{0.0, 100.0}}，实际 {val}"
        );
    }

    /// Sawtooth 波形：VT_R8 + 值 ∈ [0, 100)（锯齿不到达上界）。
    #[test]
    fn read_sawtooth_real8_in_range() {
        let ds = SimDataSource::new(5);
        let (v, q, _) = ds.read("Sawtooth.Real8.0");
        assert_eq!(q, OPC_QUALITY_GOOD);
        assert_eq!(vt_of(&v), VT_R8);
        let val = variant_as_r8(&v).expect("Sawtooth.Real8 应 VT_R8");
        assert!(
            (0.0..100.0).contains(&val),
            "Sawtooth 值域 [0,100)，实际 {val}"
        );
    }

    /// Triangle 波形：VT_R8 + 值 ∈ [0, 100]（三角可达上下界）。
    #[test]
    fn read_triangle_real8_in_range() {
        let ds = SimDataSource::new(5);
        let (v, q, _) = ds.read("Triangle.Real8.0");
        assert_eq!(q, OPC_QUALITY_GOOD);
        assert_eq!(vt_of(&v), VT_R8);
        let val = variant_as_r8(&v).expect("Triangle.Real8 应 VT_R8");
        assert!(
            (0.0..=100.0).contains(&val),
            "Triangle 值域 [0,100]，实际 {val}"
        );
    }

    #[test]
    fn read_unknown_is_bad() {
        let ds = SimDataSource::new(5);
        let (_v, q, _) = ds.read("nope.0");
        assert_eq!(q, OPC_QUALITY_BAD);
    }

    #[test]
    fn write_counter_round_trip() {
        let ds = SimDataSource::new(5);
        assert_eq!(ds.write("BucketBrigade.Int4.2", &variant_i4(42)), S_OK);
        let (v, q, _) = ds.read("BucketBrigade.Int4.2");
        assert_eq!(q, OPC_QUALITY_GOOD);
        assert_eq!(variant_as_i4(&v), Some(42));
    }

    #[test]
    fn write_register_round_trip() {
        let ds = SimDataSource::new(5);
        assert_eq!(ds.write("WriteTag.Int4.1", &variant_i4(7)), S_OK);
        let (v, _, _) = ds.read("WriteTag.Int4.1");
        assert_eq!(variant_as_i4(&v), Some(7));
    }

    #[test]
    fn write_readonly_denied() {
        let ds = SimDataSource::new(5);
        assert_eq!(ds.write("Random.Int4.0", &variant_i4(1)), E_ACCESSDENIED);
    }

    #[test]
    fn write_wrong_type_invalidarg() {
        let ds = SimDataSource::new(5);
        assert_eq!(
            ds.write("BucketBrigade.Int4.0", &variant_r8(1.0)),
            E_INVALIDARG
        );
    }

    #[test]
    fn write_unknown_denied() {
        let ds = SimDataSource::new(5);
        assert_eq!(ds.write("nope.0", &variant_i4(1)), E_ACCESSDENIED);
    }

    /// `WriteVQT`：quality/timestamp 覆盖在读时生效；普通 `write` 清除覆盖回落默认。
    #[test]
    fn write_vqt_overrides_quality_and_timestamp_until_plain_write() {
        let ds = SimDataSource::new(5);
        let stamp = FILETIME {
            dwLowDateTime: 123_456,
            dwHighDateTime: 7,
        };
        assert_eq!(
            ds.write_vqt("WriteTag.Int4.0", &variant_i4(9), Some(0x40), Some(stamp)),
            S_OK
        );
        let (v, quality, ts) = ds.read("WriteTag.Int4.0");
        assert_eq!(variant_as_i4(&v), Some(9));
        assert_eq!(quality, 0x40, "应回读 VQT 指定的 quality");
        assert_eq!(
            filetime_to_u64(ts),
            filetime_to_u64(stamp),
            "应回读指定时间戳"
        );

        // 普通 write 清除覆盖 → GOOD + 当前时间（远晚于 1601）。
        assert_eq!(ds.write("WriteTag.Int4.0", &variant_i4(10)), S_OK);
        let (v, quality, ts) = ds.read("WriteTag.Int4.0");
        assert_eq!(variant_as_i4(&v), Some(10));
        assert_eq!(quality, OPC_QUALITY_GOOD);
        assert!(ts.dwHighDateTime > 0, "应回落当前时间");

        // 仅指定 quality（timestamp=None）：quality 生效、时间戳回落当前时间。
        assert_eq!(
            ds.write_vqt(
                "BucketBrigade.Int4.0",
                &variant_i4(5),
                Some(OPC_QUALITY_BAD),
                None
            ),
            S_OK
        );
        let (v, quality, ts) = ds.read("BucketBrigade.Int4.0");
        assert_eq!(variant_as_i4(&v), Some(5));
        assert_eq!(quality, OPC_QUALITY_BAD);
        assert!(ts.dwHighDateTime > 0);
    }

    /// 写值按原样存储：EU range 仅用于 deadband 元数据，不做截断。
    #[test]
    fn write_out_of_eu_range_is_stored_as_is() {
        let ds = SimDataSource::new(5);
        assert_eq!(ds.write("BucketBrigade.Int4.0", &variant_i4(250)), S_OK);
        let (v, _, _) = ds.read("BucketBrigade.Int4.0");
        assert_eq!(variant_as_i4(&v), Some(250));
    }

    #[test]
    fn item_meta_known_and_writable_flag() {
        let ds = SimDataSource::new(5);
        let m = ds.item_meta("BucketBrigade.Int4.0").expect("meta");
        assert_eq!(m.data_type, VT_I4);
        assert!(m.writable);
        let ro = ds.item_meta("Random.Real8.0").expect("meta");
        assert!(!ro.writable);
        assert!(ds.item_meta("nope").is_none());
    }

    #[test]
    fn item_range_eu() {
        let ds = SimDataSource::new(5);
        assert_eq!(ds.item_range("Random.Int4.0"), Some((0.0, 100.0)));
        assert_eq!(ds.item_range("WriteTag.Int4.0"), None);
    }

    /// 越界 index（count=5，请求 .99）= 不存在 item → read 必须 BAD quality。
    #[test]
    fn read_out_of_range_index_is_bad() {
        let ds = SimDataSource::new(5);
        let (_v, q, _ts) = ds.read("Random.Int4.99");
        assert_eq!(q, OPC_QUALITY_BAD, "越界 index 应 BAD");
    }

    /// 越界 index → item_meta 必须 None（AddItems 拒收不存在的 item）。
    #[test]
    fn item_meta_out_of_range_is_none() {
        let ds = SimDataSource::new(5);
        assert!(
            ds.item_meta("Random.Int4.99").is_none(),
            "越界 index 应无 meta"
        );
    }

    /// 越界 index → write 必须 E_ACCESSDENIED（与未知 item 拒写一致）。
    #[test]
    fn write_out_of_range_denied() {
        let ds = SimDataSource::new(5);
        assert_eq!(
            ds.write("BucketBrigade.Int4.99", &variant_i4(1)),
            E_ACCESSDENIED,
            "越界 index 应 E_ACCESSDENIED"
        );
    }

    /// 非规范序号（前导零/正号/空白）不是合法 item_id（与旧 leaves 精确匹配语义一致）。
    #[test]
    fn non_canonical_index_is_unknown() {
        let ds = SimDataSource::new(5);
        for id in [
            "Random.Int4.00",
            "Random.Int4.+0",
            "Random.Int4. 0",
            "Random.Int4.-1",
        ] {
            let (_v, q, _) = ds.read(id);
            assert_eq!(q, OPC_QUALITY_BAD, "{id} 应视为未知");
            assert!(ds.item_meta(id).is_none(), "{id} 应无 meta");
        }
        assert_eq!(
            ds.write("BucketBrigade.Int4.00", &variant_i4(1)),
            E_ACCESSDENIED
        );
    }

    /// 读 VARIANT 的 vt 判别（测试辅助，集中 unsafe）。
    fn vt_of(v: &VARIANT) -> VARENUM {
        // SAFETY: 只读 vt 判别字段；v 是自构造有效 VARIANT。
        unsafe { (*v.Anonymous.Anonymous).vt }
    }

    /// 解析 `VT_R8` VARIANT → f64；类型不符返回 `None`（测试辅助，集中 unsafe）。
    fn variant_as_r8(v: &VARIANT) -> Option<f64> {
        // SAFETY: 只读 vt 判别 + dblVal；v 是自构造有效 VARIANT。
        unsafe {
            ((*v.Anonymous.Anonymous).vt == VT_R8)
                .then_some((*v.Anonymous.Anonymous).Anonymous.dblVal)
        }
    }
}
