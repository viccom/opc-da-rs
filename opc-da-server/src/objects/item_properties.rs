//! OPC DA item 属性的**单一事实源**：内置 4 属性的 id / vt / 描述，以及单属性取值。
//!
//! 两个消费者都从这里取元数据与取值，避免各维护一份表导致漂移：
//! - [`crate::objects::server`] 的 `IOPCItemProperties`（DA 2.0：Query / Get / Lookup）；
//! - [`crate::objects::browse_da3`] 的 `IOPCBrowse` 属性块（DA 3.0）。
//!
//! 消费者各自保留自己的 COM 编排与错误语义（如 `dwcount == 0` 是否 `E_POINTER`、未知 item
//! 是整调用失败还是逐项 `hrErrorID`），本模块只负责"属性是什么、值是多少"。

use windows::Win32::Foundation::S_OK;
use windows::Win32::System::Variant::{VARIANT, VT_I2, VT_I4, VT_R8};
use windows::core::HRESULT;

use crate::data_source::{ItemMeta, variant_i2, variant_i4, variant_r8};
use crate::objects::opc_error::OPC_E_INVALID_PID;
use opc_da_client::bindings::da::{
    OPC_ANALOG, OPC_PROPERTY_ACCESS_RIGHTS, OPC_PROPERTY_DATATYPE, OPC_PROPERTY_EU_TYPE,
    OPC_PROPERTY_HIGH_EU, OPC_PROPERTY_LOW_EU, OPC_PROPERTY_QUALITY, OPC_PROPERTY_VALUE,
};

/// 一条内置属性的元数据。
///
/// `vt` 是该属性**值**的 VARIANT 类型；`VALUE` 的 vt 等于 item 的 canonical 类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PropertySpec {
    /// 属性 id（`OPC_PROPERTY_*`）。
    pub id: u32,
    /// 属性值的 `VT_*`。
    pub vt: u16,
    /// 人类可读描述（`QueryAvailableProperties` 原样返回给 client）。
    pub description: &'static str,
}

/// 内置 4 属性的 id，固定顺序：DATATYPE / VALUE / QUALITY / ACCESS_RIGHTS。
#[allow(dead_code)] // 测试锁顺序用；生产侧直接用 builtin_specs / available_specs
pub const BUILTIN_PROPERTY_IDS: [u32; 4] = [
    OPC_PROPERTY_DATATYPE,
    OPC_PROPERTY_VALUE,
    OPC_PROPERTY_QUALITY,
    OPC_PROPERTY_ACCESS_RIGHTS,
];

/// 按固定顺序返回内置 4 属性的元数据（`VALUE` 的 vt 取 item 的 canonical 类型）。
#[must_use]
pub fn builtin_specs(meta: ItemMeta) -> [PropertySpec; 4] {
    [
        PropertySpec {
            id: OPC_PROPERTY_DATATYPE,
            vt: VT_I2.0,
            description: "Data type",
        },
        PropertySpec {
            id: OPC_PROPERTY_VALUE,
            vt: meta.data_type.0,
            description: "Value",
        },
        PropertySpec {
            id: OPC_PROPERTY_QUALITY,
            vt: VT_I2.0,
            description: "Quality",
        },
        PropertySpec {
            id: OPC_PROPERTY_ACCESS_RIGHTS,
            vt: VT_I4.0,
            description: "Access Rights",
        },
    ]
}

/// 该 item 可查询的全部属性：内置 4 个 + （有 EU range 时）EU_TYPE/LOW_EU/HIGH_EU。
#[must_use]
pub fn available_specs(meta: ItemMeta, range: Option<(f64, f64)>) -> Vec<PropertySpec> {
    let mut specs = builtin_specs(meta).to_vec();
    if range.is_some() {
        specs.extend([
            PropertySpec {
                id: OPC_PROPERTY_EU_TYPE,
                vt: VT_I4.0,
                description: "EU Type",
            },
            PropertySpec {
                id: OPC_PROPERTY_LOW_EU,
                vt: VT_R8.0,
                description: "Low EU",
            },
            PropertySpec {
                id: OPC_PROPERTY_HIGH_EU,
                vt: VT_R8.0,
                description: "High EU",
            },
        ]);
    }
    specs
}

/// 访问权限位：`OPC_READABLE`(1)，可写时再或上 `OPC_WRITEABLE`(2)。
#[must_use]
pub fn access_rights(meta: ItemMeta) -> i32 {
    if meta.writable { 3 } else { 1 }
}

/// 单条属性的取值 → `(value, hr)`。
///
/// - `read_v` / `read_q` 是调用方对该 item 做的一次 [`DataSource::read`] 结果
///   （`VALUE` / `QUALITY` 共用，避免重复读）；
/// - `range` 是该 item 的 EU range（`None` 时 EU 属性返回 `OPC_E_INVALID_PID`）；
/// - 未知属性 id → `(VT_EMPTY, OPC_E_INVALID_PID)`（不读数据源）。
///
/// `VALUE` 返回 `read_v` 的深拷贝（windows-rs `VARIANT::clone` 走 `VariantCopy`），
/// 调用方随后 `ptr::write` 进 client 拥有的数组即可。
pub fn property_value(
    pid: u32,
    meta: ItemMeta,
    read_v: &VARIANT,
    read_q: u16,
    range: Option<(f64, f64)>,
) -> (VARIANT, HRESULT) {
    match pid {
        OPC_PROPERTY_DATATYPE => (variant_i2(meta.data_type.0.cast_signed()), S_OK),
        OPC_PROPERTY_VALUE => (read_v.clone(), S_OK),
        OPC_PROPERTY_QUALITY => (variant_i2(read_q.cast_signed()), S_OK),
        OPC_PROPERTY_ACCESS_RIGHTS => (variant_i4(access_rights(meta)), S_OK),
        OPC_PROPERTY_EU_TYPE => match range {
            Some(_) => (variant_i4(OPC_ANALOG.0), S_OK),
            None => (VARIANT::default(), OPC_E_INVALID_PID),
        },
        OPC_PROPERTY_LOW_EU => match range {
            Some((low, _)) => (variant_r8(low), S_OK),
            None => (VARIANT::default(), OPC_E_INVALID_PID),
        },
        OPC_PROPERTY_HIGH_EU => match range {
            Some((_, high)) => (variant_r8(high), S_OK),
            None => (VARIANT::default(), OPC_E_INVALID_PID),
        },
        _ => (VARIANT::default(), OPC_E_INVALID_PID),
    }
}

/// 按 id 查内置元数据（未知 id → `None`）。
pub fn find_spec(specs: &[PropertySpec], pid: u32) -> Option<&PropertySpec> {
    specs.iter().find(|s| s.id == pid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data_source::{DataSource, SimDataSource};
    use windows::Win32::System::Variant::VT_EMPTY;

    /// 内置表：固定顺序 / id / vt / 描述；VALUE 的 vt 跟随 canonical 类型。
    #[test]
    fn builtin_specs_follow_canonical_type() {
        let ds = SimDataSource::new();
        let i4 = ds.item_meta("Random.Int4").expect("meta Random.Int4");
        let r8 = ds.item_meta("Random.Real8").expect("meta Random.Real8");
        let specs = builtin_specs(i4);
        assert_eq!(
            specs.iter().map(|s| s.id).collect::<Vec<_>>(),
            BUILTIN_PROPERTY_IDS
        );
        assert_eq!(specs[0].vt, VT_I2.0);
        assert_eq!(specs[1].vt, VT_I4.0, "VALUE vt = canonical(VT_I4)");
        assert_eq!(specs[2].vt, VT_I2.0);
        assert_eq!(specs[3].vt, VT_I4.0);
        assert_eq!(
            specs.iter().map(|s| s.description).collect::<Vec<_>>(),
            vec!["Data type", "Value", "Quality", "Access Rights"]
        );
        let specs_r8 = builtin_specs(r8);
        assert_eq!(specs_r8[1].vt, 0x0005, "VALUE vt = canonical(VT_R8)");
        assert_eq!(
            find_spec(&specs, OPC_PROPERTY_QUALITY).map(|s| s.vt),
            Some(VT_I2.0)
        );
        assert_eq!(find_spec(&specs, 9999), None);
    }

    /// 权限位：Random 只读 → 1；Bucket Brigade 可写 → 3。
    #[test]
    fn access_rights_writable_vs_readonly() {
        let ds = SimDataSource::new();
        let ro = ds.item_meta("Random.Int4").expect("meta");
        let rw = ds.item_meta("Bucket Brigade.Int4").expect("meta");
        assert_eq!(access_rights(ro), 1);
        assert_eq!(access_rights(rw), 3);
    }

    /// 取值：4 个内置属性的类型与 hr；未知 id → VT_EMPTY + OPC_E_INVALID_PID；VALUE 为深拷贝。
    #[test]
    fn property_value_known_and_unknown() {
        let ds = SimDataSource::new();
        let meta = ds.item_meta("Random.Int4").expect("meta");
        let (read_value, read_quality, _) = ds.read("Random.Int4");
        // SAFETY: 联合体字段读取；按对应 vt 读。
        unsafe {
            let (datatype, hr) =
                property_value(OPC_PROPERTY_DATATYPE, meta, &read_value, read_quality, None);
            assert_eq!(hr, S_OK);
            assert_eq!(datatype.vt(), VT_I2);
            assert_eq!(
                (*datatype.Anonymous.Anonymous).Anonymous.iVal,
                VT_I4.0.cast_signed()
            );

            let (value, hr) =
                property_value(OPC_PROPERTY_VALUE, meta, &read_value, read_quality, None);
            assert_eq!(hr, S_OK);
            assert_eq!(value.vt(), VT_I4);
            assert_eq!(
                (*value.Anonymous.Anonymous).Anonymous.lVal,
                (*read_value.Anonymous.Anonymous).Anonymous.lVal
            );

            let (quality, hr) =
                property_value(OPC_PROPERTY_QUALITY, meta, &read_value, read_quality, None);
            assert_eq!(hr, S_OK);
            assert_eq!(
                (*quality.Anonymous.Anonymous).Anonymous.iVal,
                read_quality.cast_signed()
            );

            let (access, hr) = property_value(
                OPC_PROPERTY_ACCESS_RIGHTS,
                meta,
                &read_value,
                read_quality,
                None,
            );
            assert_eq!(hr, S_OK);
            assert_eq!(
                (*access.Anonymous.Anonymous).Anonymous.lVal,
                1,
                "Random 只读"
            );

            let (unknown, hr) = property_value(9999, meta, &read_value, read_quality, None);
            assert_eq!(hr, OPC_E_INVALID_PID);
            assert_eq!(unknown.vt(), VT_EMPTY);
        }
    }

    /// EU 属性：有 range 时 available_specs 追加 EU_TYPE/LOW_EU/HIGH_EU，取值正确；
    /// 无 range 时这些属性返回 INVALID_PID。
    #[test]
    fn eu_properties_follow_item_range() {
        use windows::Win32::System::Variant::VT_R8;

        let ds = SimDataSource::new();
        let meta = ds.item_meta("Random.Int4").expect("meta");
        let range = Some((10.0, 90.0));
        let specs = available_specs(meta, range);
        assert_eq!(specs.len(), 7, "4 内置 + 3 EU");
        assert_eq!(
            find_spec(&specs, OPC_PROPERTY_EU_TYPE).map(|s| s.vt),
            Some(VT_I4.0)
        );
        assert_eq!(
            find_spec(&specs, OPC_PROPERTY_LOW_EU).map(|s| s.vt),
            Some(VT_R8.0)
        );
        // SAFETY: 自构造 VARIANT，只读联合体字段。
        unsafe {
            let (v, hr) = property_value(OPC_PROPERTY_EU_TYPE, meta, &VARIANT::default(), 0, range);
            assert_eq!(hr, S_OK);
            assert_eq!(v.vt(), VT_I4);
            assert_eq!(
                (*v.Anonymous.Anonymous).Anonymous.lVal,
                OPC_ANALOG.0,
                "ANALOG EU type"
            );
            let (high, hr) =
                property_value(OPC_PROPERTY_HIGH_EU, meta, &VARIANT::default(), 0, range);
            assert_eq!(hr, S_OK);
            assert_eq!(high.vt(), VT_R8);
            assert!(
                ((*high.Anonymous.Anonymous).Anonymous.dblVal - 90.0).abs() < f64::EPSILON,
                "HIGH_EU = range.1"
            );
            let (_, hr) = property_value(OPC_PROPERTY_HIGH_EU, meta, &VARIANT::default(), 0, None);
            assert_eq!(hr, OPC_E_INVALID_PID, "无 range 时 EU 属性不可用");
        }
    }
}
