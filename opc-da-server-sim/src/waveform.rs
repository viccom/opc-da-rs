//! 值生成器——read-time 纯计算（无 IO，确定性）。
//!
//! 仅覆盖"时间函数"类波形（random/square/sawtooth/triangle/altbool/systime）。
//! `Counter`/`Register` 读寄存器，在 `data_source.rs` 的 `read` 里直接处理，不走本模块。

/// tag 值的生成方式（与 `tags::TagType.kind` 对应）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TagKind {
    /// `Random.Int4`：`(index * K + elapsed_secs) % 101`（0..=100 整数）。
    RandomInt4,
    /// `Random.Real8`：`(index * K + elapsed_secs) % 10001 / 100.0`（两位小数）。
    RandomReal8,
    Square,
    Sawtooth,
    Triangle,
    AltBool,
    SysTime,
    Counter,
    Register,
}

/// 按 `kind` 生成 read-time 值（f64）。`Counter`/`Register` 不应调用本函数（caller 分流）。
///
/// - `index` = tag 实例序号（用于相位错开）
/// - `elapsed_secs` = server 启动至今的整秒
#[must_use]
pub fn value(kind: TagKind, index: u64, elapsed_secs: u64) -> f64 {
    let t = elapsed_secs.wrapping_add(index);
    match kind {
        TagKind::RandomInt4 => {
            let mixed = random_seed(index, elapsed_secs) % 101;
            f64::from(u32::try_from(mixed).unwrap_or(0))
        }
        TagKind::RandomReal8 => {
            let mixed = random_seed(index, elapsed_secs) % 10_001;
            f64::from(u32::try_from(mixed).unwrap_or(0)) / 100.0
        }
        TagKind::Square => {
            if t.is_multiple_of(2) {
                100.0
            } else {
                0.0
            }
        }
        TagKind::Sawtooth => {
            let p = t % 10;
            f64::from(u32::try_from(p).unwrap_or(0)) / 10.0 * 100.0
        }
        TagKind::Triangle => {
            let p = t % 10;
            let tri = if p < 5 { p } else { 10 - p };
            f64::from(u32::try_from(tri).unwrap_or(0)) / 5.0 * 100.0
        }
        TagKind::AltBool => {
            if t.is_multiple_of(2) {
                1.0
            } else {
                0.0
            }
        }
        TagKind::SysTime => std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64()),
        TagKind::Counter | TagKind::Register => 0.0,
    }
}

/// Random 种子：`index * K + elapsed_secs`（wrapping）。Int4 模 101、Real8 模 10001 复用。
fn random_seed(index: u64, elapsed_secs: u64) -> u64 {
    index.wrapping_mul(2_654_435_761).wrapping_add(elapsed_secs)
}

#[cfg(test)]
#[allow(clippy::float_cmp)] // 浮点比较均为 bit 级确定性（square/altbool/sawtooth/triangle 全是整数 × 幂运算结果，无误差累积）
mod tests {
    use super::*;

    #[test]
    fn random_int4_matches_spec_formula() {
        for (index, elapsed) in [(0u64, 0u64), (1, 0), (1, 1), (7, 3), (100, 59)] {
            let expected = index.wrapping_mul(2_654_435_761).wrapping_add(elapsed) % 101;
            assert_eq!(
                value(TagKind::RandomInt4, index, elapsed),
                f64::from(u32::try_from(expected).unwrap_or(u32::MAX)),
                "RandomInt4({index}, {elapsed})"
            );
        }
    }

    #[test]
    fn random_real8_matches_spec_and_has_centi_resolution() {
        // (1 * 2_654_435_761) % 10001 = 344 → 3.44
        assert!((value(TagKind::RandomReal8, 1, 0) - 3.44).abs() < 1e-9);
        let vals: Vec<f64> = (0..5).map(|i| value(TagKind::RandomReal8, i, 0)).collect();
        assert!(
            vals.iter().all(|v| (0.0..=100.0).contains(v)),
            "Real8 应在 [0,100]"
        );
        assert!(
            vals.iter().any(|v| v.fract() != 0.0),
            "Real8 应有两位小数（非整数值）: {vals:?}"
        );
        assert_ne!(
            value(TagKind::RandomInt4, 1, 0),
            value(TagKind::RandomReal8, 1, 0),
            "同 index 两种 Random 类型不再共用粒度"
        );
    }

    #[test]
    fn square_is_0_or_100() {
        assert_eq!(value(TagKind::Square, 0, 0), 100.0);
        assert_eq!(value(TagKind::Square, 1, 0), 0.0);
        assert_eq!(value(TagKind::Square, 0, 1), 0.0);
    }

    #[test]
    fn sawtooth_in_range() {
        for s in 0..20 {
            let v = value(TagKind::Sawtooth, 0, s);
            assert!((0.0..100.0).contains(&v), "sawtooth {v} 越界 (s={s})");
        }
    }

    #[test]
    fn triangle_in_range_and_peaks() {
        assert_eq!(value(TagKind::Triangle, 0, 0), 0.0);
        let mid = value(TagKind::Triangle, 0, 5);
        assert!((mid - 100.0).abs() < 1e-9, "三角峰值应 100，实际 {mid}");
    }

    #[test]
    fn alt_bool_toggles() {
        assert_eq!(value(TagKind::AltBool, 0, 0), 1.0);
        assert_eq!(value(TagKind::AltBool, 0, 1), 0.0);
    }

    #[test]
    fn sys_time_is_plausible_unix_epoch_seconds() {
        // 2020-01-01 之后的 epoch 秒（f64）；只验证量级合理（不依赖当前墙钟）。
        let v = value(TagKind::SysTime, 0, 0);
        assert!(v > 1_577_836_800.0, "SysTime 应为 UNIX epoch 秒，实际 {v}");
    }

    #[test]
    fn index_shifts_phase() {
        let differ = (0..10).any(|i| {
            let a = value(TagKind::Sawtooth, i, 7);
            let b = value(TagKind::Sawtooth, 0, 7);
            a != b
        });
        assert!(differ, "index 应错开相位");
    }
}
