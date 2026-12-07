//! AI 在场标记（只给复盘用）
//!
//! T77 帧到达时写 `game{id}_ai-decision.json`：文件存在 = 本局 AI 陪到局终；
//! 中途退出不写。内容只放「AI 最终状态」（开始回合 / 最后一手估分），不含过程。

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// 判定「单帧空壳」的 firstTurn 下限：在线从 T77 帧启动时 firstTurn = 77
const SHELL_FIRST_TURN: i32 = 70;

use anyhow::Result;
use matsuri_ai::{OnlineTurnOutput, TurnKind};
use umasim::search::FlatSearchGame;

/// 逐回合运气条目（schema 3：保留 `total`/`delta` 兼容别名并写入零漂移新字段）
#[derive(Debug, Clone)]
struct LuckTraceEntry {
    turn: i32,
    pure_luck_total: f64,
    pure_luck_delta: Option<f64>,
    skill_gain_total: Option<f64>,
    regret_total: Option<f64>,
    p90_prob: Option<f64>,
}

/// 一局的 AI 侧状态（跨帧累积，换局重置）
#[derive(Debug, Default)]
pub struct AiTrace {
    epoch: Option<u64>,
    first_turn: Option<i32>,
    last_turn: Option<i32>,
    expected: Option<f64>,
    rank: Option<String>,
    /// 逐回合运气轨迹（每回合保留最后一条）
    luck: Vec<LuckTraceEntry>,
    written: bool,
}

impl AiTrace {
    /// 逐帧观察：只在决策帧更新「最后一手」；换局重置
    pub fn observe(&mut self, output: &OnlineTurnOutput) {
        if self.epoch != Some(output.epoch) {
            self.epoch = Some(output.epoch);
            self.first_turn = None;
            self.last_turn = None;
            self.expected = None;
            self.rank = None;
            self.luck.clear();
            self.written = false;
        }
        if output.kind != TurnKind::Decision {
            return;
        }
        if self.first_turn.is_none() {
            self.first_turn = Some(output.view.turn.turn);
        }
        self.last_turn = Some(output.view.turn.turn);
        let luck_entry = if let Some(snap) = &output.luck_p90 {
            Some(LuckTraceEntry {
                turn: output.view.turn.turn,
                pure_luck_total: snap.total_luck,
                pure_luck_delta: snap.delta_luck,
                skill_gain_total: Some(snap.total_skill),
                regret_total: Some(snap.total_regret),
                p90_prob: Some(snap.p90_prob),
            })
        } else {
            output
                .record
                .as_ref()
                .and_then(|record| record.luck.as_ref())
                .map(|luck| LuckTraceEntry {
                    turn: output.view.turn.turn,
                    pure_luck_total: luck.snapshot.total_luck_score,
                    pure_luck_delta: luck.snapshot.last_turn_delta,
                    skill_gain_total: None,
                    regret_total: None,
                    p90_prob: None,
                })
        };
        if let Some(entry) = luck_entry {
            // 同回合重复决策复用同一运气快照，只保留一条，避免数组里出现重复回合
            match self.luck.last_mut() {
                Some(last) if last.turn == entry.turn => *last = entry,
                _ => self.luck.push(entry),
            }
        }
        if let Some(summary) = &output.summary {
            self.expected = Some(summary.expected_score);
            self.rank = Some(summary.expected_rank.clone());
        } else if let Ok(score) = output.game.search_score(1.0) {
            self.expected = Some(score);
            self.rank = None;
        }
    }

    /// 局终写一次（同一局重复调用只写第一份）
    pub fn flush(&mut self, output: &OnlineTurnOutput, dir: &Path, mode: &str) -> Result<()> {
        if self.written {
            return Ok(());
        }
        let cfg = &output.game.config;
        let qie = match cfg.pre.qie {
            matsuri_core::Qie::None => "none",
            matsuri_core::Qie::Xiaoqie => "xiaoqie",
            matsuri_core::Qie::Qiezhe => "qiezhe",
        };
        let payload = serde_json::json!({
            "schema": 3,
            "game": output.epoch,
            "turn": output.view.turn.turn,
            "firstTurn": self.first_turn,
            "lastTurn": self.last_turn,
            "expected": self.expected,
            "rank": self.rank,
            "mode": mode,
            "params": {
                "ptFavorRate": cfg.deck.trainer.pt_favor_rate,
                "searchN": cfg.search.search_n,
                "qie": qie,
                "hintEfficiency": cfg.pre.hint_efficiency,
            },
            "luck": self
                .luck
                .iter()
                .map(|e| {
                    serde_json::json!({
                        "turn": e.turn,
                        "total": e.pure_luck_total,
                        "delta": e.pure_luck_delta,
                        "pure_luck_total": e.pure_luck_total,
                        "pure_luck_delta": e.pure_luck_delta,
                        "skill_gain_total": e.skill_gain_total,
                        "regret_total": e.regret_total,
                        "p90_prob": e.p90_prob,
                    })
                })
                .collect::<Vec<_>>(),
            "writtenAt": now_ms(),
        });
        std::fs::create_dir_all(dir)?;
        let path = dir.join(format!("game{}_ai-decision.json", output.epoch));
        // 门禁：本次若只是 T77 单帧运行（firstTurn 晚于开局），且已有记录，
        // 不覆盖，避免把全程在线写出的逐回合 luck 覆盖成空壳。
        if path.exists()
            && self
                .first_turn
                .is_some_and(|first| first >= SHELL_FIRST_TURN)
        {
            self.written = true;
            return Ok(());
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&payload)?)?;
        std::fs::rename(&tmp, &path)?;
        self.written = true;
        Ok(())
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use matsuri_core::luck::{LuckP90Snapshot, QuitStatus};

    #[test]
    fn flush_writes_regret_total_in_luck_entries() {
        let game = matsuri_core::testing::sample_game();
        let view = game.view();
        let snap = LuckP90Snapshot {
            delta_luck: Some(-50.0),
            total_luck: -100.0,
            delta_skill: Some(80.0),
            total_skill: 260.0,
            total_regret: 120.0,
            luck_z: -0.25,
            p90_prob: 0.15,
            p90_z: 1.04,
            sigma_rem: 1100.0,
            mid_entry: false,
            quit_status: QuitStatus::Ok,
        };
        let output = OnlineTurnOutput {
            turn: 20,
            epoch: 999_001,
            scenario: "matsuri".to_string(),
            frame_digest: 1,
            story_id: None,
            story_options: Vec::new(),
            kind: TurnKind::Decision,
            record: None,
            skip_reason: None,
            notes: Vec::new(),
            view,
            search_backed: true,
            verify: None,
            game,
            actions: Vec::new(),
            candidate_scores: Vec::new(),
            summary: None,
            luck_p90: Some(snap),
        };

        let dir = std::env::temp_dir().join(format!(
            "matsuri_ai_trace_test_{}_{}",
            std::process::id(),
            now_ms()
        ));
        let mut trace = AiTrace::default();
        trace.observe(&output);
        trace.flush(&output, &dir, "search").expect("flush");

        let path = dir.join("game999001_ai-decision.json");
        let raw = std::fs::read_to_string(&path).expect("read trace");
        let parsed: serde_json::Value = serde_json::from_str(&raw).expect("parse json");
        assert_eq!(parsed["schema"], 3);
        assert_eq!(parsed["luck"][0]["skill_gain_total"], 260.0);
        assert_eq!(parsed["luck"][0]["regret_total"], 120.0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
