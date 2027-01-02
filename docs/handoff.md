# 会话交接

> 更新：2026-12-22。只留接续入口、未完成项与坑；剧本功能待办见 [todo.md](todo.md)，架构债口径见 [ADR-0011](adr/已采纳/0011-已采纳-模块环与字段泄漏收敛方案.md)，当前默认搜索范式见 [ADR-0013](adr/已采纳/0013-已采纳-RACE+APEX与v4v2双头ExIt+PKPO默认范式.md)。

## 当前状态

- 分支：`feat/v4-exit-pkpo-apex-default`，最新功能提交 `54387c3`（物理修准、v4/v2 双头 ExIt+PKPO 重训并切换默认搜索为 `Race + APEX`）；引擎子模块 `umaai_next` 指向 `1c3e95d`。新会话先跑 `git status --short` 与 `git log --oneline -3`。
- **当前生产默认**：`[search] scheme = "race"`、`search_n = 8192`、`advice_full_race = true`、`[search.apex] enabled = true`（`temperature = 2500.0`），自动载入 `data/distilled_apex.toml`（1,985 参 v4 动作残差头）与 `data/advice_head_apex.toml`（1,217 参 v2 教诲宏观排序头）；D-ARC 与 SAU 均默认关闭，按需切换。
- **已落地关键项（详情见 [changelog.md](changelog.md)）**：
  - 2026-12-18：终局技能分切换两段凹模型（`eval_skill_score` / `[score.skill_eval]`），搜索 `pt_favor_rate` 解耦默认 `1.0`，全链路统一 `Game::calc_score()` 并接入 `baseGame.skillHints`。
  - 2026-12-21：APEX 下 `paired_se` / `last_ordered_display` 无损逆映射官方分口径统一、事件 rollout 修复与双方案 `bench luck` 标定。
  - 2026-12-22：底层 `hand_base` 4 处物理修准、v4/v2 `H=32` 双头两轮 APEX ExIt + 纯高 $K$ PKPO、默认切换 `Race + APEX`，四行基线已重录（`a-normal` 手写 `84052.0` / 搜索 `85629.1`；`b-ideal` 手写 `87967.1` / 搜索 `89044.8`）。
  - 2026-12-22：完成文档清理（删除 `review_status_2026-11-23.md` / `search_sh.md` / `wave4_plan.md`，归档 [ADR-0012](adr/已取代/0012-已取代-RACE+SAU最终搜索范式.md) 并新增 [ADR-0013](adr/已采纳/0013-已采纳-RACE+APEX与v4v2双头ExIt+PKPO默认范式.md)）。

## 未完成

### U1｜启动器 Windows 烟测

配置接线与运行设置写覆盖层（`umaai-launcher` 写安装根 `matsuri_config.toml`）已有引擎单测，但 Windows 安装 / 重启 / 清理、运行设置持久化（改四项 → 退出 → 重新打开仍在）与两套配置（matsuri + 虚构档）未实跑，流程见 [发布说明](release.md)。单测与配置接线通过不等于烟测完成。

### U2｜剧本功能未决

以 [todo.md](todo.md) 为准：默认档换耐卡重扫、GA 适应度与 `wisdom_build` 优化、S9 固定种子基线测试、教诲窗口级 horizon、hint 产出偏差、搜索失败与新鲜度门禁、训练/协议验算守门、T65 迁移、report 主图 T(n)、在线常驻运气写入等。

### U3｜SAU 实验归档（默认关闭、无主动推进）

`[search.sau]` 阶段 A 代码保留但默认关闭；N=8192 主对照与 N=1024 同种子对照结论见 [race_sau.md](race_sau.md)。如需重启 SAU 方向，需先由用户拍板新设计与判据。

## 坑

- **Cargo 与 `deslop-please` 共用 `target/` 锁**：同一 target 上顺序执行，不并发。
- **沙箱拒绝 PowerShell 捕获子进程输出**：改用文件重定向（`1> file 2> file`），不要 `| Out-String`。
- **`bench.exe` 经 pwsh 管道/重定向可能报命名管道拒绝**：如遇 `\\.\pipe\LOCAL\dotnet_*`，改用 `Start-Process ... -RedirectStandardOutput out -RedirectStandardError err -NoNewWindow -Wait`。
- **cargo test 子进程写系统 TEMP 报 os error 5**（如 `matsuri-cli` 的 `ai_trace` 写入用例）：跑全量测试时把 `TEMP`/`TMP` 指到工作区 `temp` 目录即可通过。

## 接续验证

从剧本仓根运行（`RAYON_NUM_THREADS=1` 保证固定根复现）：

```powershell
# 基线与快门禁
cargo run --offline --locked --release -p matsuri-tools --bin bench -- baseline
cargo run --offline --locked --release -p matsuri-tools --bin bench -- gate

# 零漂移与死区断言（APEX 默认 + D-ARC 备选）
cargo run --offline --locked --release -p matsuri-tools --bin bench -- luck --apex --games 50 --search-n 1024 --gate
cargo run --offline --locked --release -p matsuri-tools --bin bench -- luck --darc --games 50 --search-n 1024 --gate

# 固定根对拍（默认 Race + APEX）
$env:RAYON_NUM_THREADS = '1'
cargo run --offline --locked --release -p matsuri-tools --bin bench -- root --production --scheme race --turn 32 --surface train --search-n 128 --repeat 2 --seed 61444 --search-seed 61444
cargo run --offline --locked --release -p matsuri-tools --bin bench -- root --production --scheme race --turn 2 --surface advice --search-n 64 --repeat 2 --seed 61444 --search-seed 61444
cargo run --offline --locked --release -p matsuri-tools --bin bench -- root --production --scheme race --turn 0 --through-turn 20 --surface event --search-n 128 --repeat 2 --seed 61444 --search-seed 61444
```

完整回归：按仓根规则顺序执行 `cargo fmt --all --check`、`cargo clippy --workspace --all-targets --offline -- -D warnings`、`cargo test --workspace --release --offline` 与 `deslop-please --allow .deslop-please.allow`。
