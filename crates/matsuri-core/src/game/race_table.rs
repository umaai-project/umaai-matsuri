//! 比赛等级表按马娘适性合并：从「场地 × 距离」八张表挑出该马娘能参加的赛程。

use std::collections::BTreeMap;

/// 组合名里的场地段（与 `presets.race_grades` 的键一致）
const GROUND_KEYS: [&str; 2] = ["turf", "dirt"];
/// 组合名里的距离段（短 / 英里 / 中 / 长）
const DISTANCE_KEYS: [&str; 4] = ["short", "mile", "mid", "long"];
/// 合并结果长度：回合 0–71（URA 回合不进表）
pub const RACE_TABLE_LEN: usize = 72;

/// 按适性合并八张组合表
///
/// `ground` 顺序 = [草, 泥]、`distance` 顺序 = [短, 英里, 中, 长]，取值 1–8 = G–S；
/// 低于 `min_aptitude` 的组合视为不能参赛。每回合在启用组合里取**非零最小等级**
/// （1 = G1 最高 … 4 = OP），全不可用为 0。缺失、空表或长度不足的表按不可用处理。
pub fn merge_race_grades(
    tables: &BTreeMap<String, Vec<i32>>,
    ground: [i32; 2],
    distance: [i32; 4],
    min_aptitude: i32,
) -> Vec<i32> {
    let mut out = vec![0; RACE_TABLE_LEN];
    for (turn, slot) in out.iter_mut().enumerate() {
        for (ground_index, ground_key) in GROUND_KEYS.iter().enumerate() {
            if ground[ground_index] < min_aptitude {
                continue;
            }
            for (distance_index, distance_key) in DISTANCE_KEYS.iter().enumerate() {
                if distance[distance_index] < min_aptitude {
                    continue;
                }
                let key = format!("{ground_key}_{distance_key}");
                let Some(grades) = tables.get(&key) else {
                    continue;
                };
                let Some(&grade) = grades.get(turn) else {
                    continue;
                };
                if grade > 0 && (*slot == 0 || grade < *slot) {
                    *slot = grade;
                }
            }
        }
    }
    out
}

/// 当前适性下启用的「场地 × 距离」组合名（显示用，顺序固定为草/泥 × 短/英里/中/长）
pub fn enabled_combinations(
    ground: [i32; 2],
    distance: [i32; 4],
    min_aptitude: i32,
) -> Vec<String> {
    let mut out = Vec::new();
    for (ground_index, ground_key) in GROUND_KEYS.iter().enumerate() {
        if ground[ground_index] < min_aptitude {
            continue;
        }
        for (distance_index, distance_key) in DISTANCE_KEYS.iter().enumerate() {
            if distance[distance_index] < min_aptitude {
                continue;
            }
            out.push(format!("{ground_key}_{distance_key}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 造一张「回合 → 等级」表
    fn table(entries: &[(usize, i32)]) -> Vec<i32> {
        let mut out = vec![0; RACE_TABLE_LEN];
        for &(turn, grade) in entries {
            out[turn] = grade;
        }
        out
    }

    /// 样例：草短 G3/G2、草中 G1、泥英里 OP
    fn sample() -> BTreeMap<String, Vec<i32>> {
        let mut tables = BTreeMap::new();
        tables.insert("turf_short".to_string(), table(&[(20, 3), (21, 2)]));
        tables.insert("turf_mid".to_string(), table(&[(20, 1)]));
        tables.insert("dirt_mile".to_string(), table(&[(30, 4)]));
        tables
    }

    /// 全达标：每回合取启用组合里的最高等级
    #[test]
    fn merges_enabled_combinations() {
        let merged = merge_race_grades(&sample(), [8, 8], [1; 4], 1);
        assert_eq!(merged[20], 1, "草中 G1 高于草短 G3");
        assert_eq!(merged[21], 2);
        assert_eq!(merged[30], 4);
        assert_eq!(merged[0], 0, "无赛程回合为 0");
    }

    /// 低于阈值的组合整段排除（短距离 E=3，阈值 A=7）
    #[test]
    fn excludes_below_threshold() {
        let merged = merge_race_grades(&sample(), [8, 8], [3, 8, 8, 8], 7);
        assert_eq!(merged[20], 1, "只剩草中的 G1");
        assert_eq!(merged[21], 0, "草短被排除");
    }

    /// 全部不达标 → 全 0
    #[test]
    fn all_excluded_is_zero() {
        let merged = merge_race_grades(&sample(), [1, 1], [1; 4], 2);
        assert!(merged.iter().all(|&grade| grade == 0));
    }

    /// 缺失或空表按不可用处理
    #[test]
    fn missing_tables_are_skipped() {
        let merged = merge_race_grades(&BTreeMap::new(), [8, 8], [8; 4], 1);
        assert_eq!(merged, vec![0; RACE_TABLE_LEN]);
    }
}
