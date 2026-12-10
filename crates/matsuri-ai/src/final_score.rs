//! 终局帧（`game{id}_finalScore.json`）的剧本门禁
//!
//! 解析与剧本 id 校验都在引擎 `umaai::protocol::parse_final_score`；本模块只钉住
//! 本剧本的 `scenarioId`，给仓内调用方一个不需要重复传常量的入口。
//!
//! 三道闸（必填解析 → `is_usable` → 局号匹配）由调用方 `OnlineSession` 按顺序执行，
//! 本模块不替调用方决定「局号不符时是否仍显示分数」。

use anyhow::Result;
use umaai::FinalScoreFrame;

use crate::frame::MATSURI_SCENARIO_ID;

/// 解析终局帧并校验剧本
pub fn parse_final_score(contents: &str) -> Result<FinalScoreFrame> {
    umaai::protocol::parse_final_score(contents, MATSURI_SCENARIO_ID)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(scenario: u32) -> String {
        format!(
            r#"{{"scenarioId":{scenario},"single_mode_chara_id":6310,"turn":77,
                "fiveStatus":[100,0,0,0,0],"fiveStatusLimit":[200,0,0,0,0],"skillPt":100}}"#
        )
    }

    /// 层1：本剧本终局帧可解析；别的剧本拒绝
    #[test]
    fn scenario_gate() {
        let parsed = parse_final_score(&frame(15)).expect("骏大祭终局帧应可解析");
        assert_eq!(parsed.epoch_key(), Some(6310));
        assert!(parse_final_score(&frame(14)).is_err(), "别的剧本应拒绝");
    }

    /// 层1：契约必填缺失时在引擎层就炸，不退化成零分
    #[test]
    fn required_fields_gate() {
        let missing = r#"{"scenarioId":15,"single_mode_chara_id":6310,"turn":77,
            "fiveStatusLimit":[200,0,0,0,0],"skillPt":100}"#;
        assert!(parse_final_score(missing).is_err(), "缺 fiveStatus 应报错");
    }
}
