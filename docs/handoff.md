# 会话交接

> 面向接续：只写当前状态、未决项与坑，细节引用 commit / changelog / 计划文档，不重复。
> 更新：2026-12-10

## 0. 一句话状态

引擎下沉 U0–U9、运气模块收口、启动器下沉均已提交（引擎 `9616942` / 剧本 `ed7f58c`），工作树干净；剩启动器的参数接线（四项）与剧本功能待办。

## 1. 当前状态

| 项 | 值 |
|---|---|
| 剧本仓 `umaai-matsuri` | HEAD `ed7f58c`，工作树干净 |
| 引擎仓 `umaai_next`（submodule） | HEAD `9616942`，与子模块指针一致（7 个 workspace crate） |
| 基线 | 引擎 15 份全绿；剧本四行 2026-12-10 复跑 delta 0.0 |
| 格式/静态检查 | 两仓 `fmt --check` / `clippy -D warnings` 绿 |
| deslop | 引擎 48 条、剧本 14 条（引擎 CI 的 deslop job 无 allow，本地必红；剧本 CI continue-on-error） |
| 构建 target | `temp/umaai_next_target` / `temp/matsuri_target` / `temp/umai_template_target` |

## 2. 未决 / 下一步

### 启动器参数接线（唯一未完成的引擎侧收口）

`umaai-launcher` 已把菜单、自检、数据/程序更新搬入引擎，但下列仍读 crate 内常量，换剧本会沿用骏大祭的值：

1. `program.rs`：频道名、包内文件表（`PROGRAM_FILES`）、`launcher_rel` / `core_rel`、验签指纹、更新后环境变量。
2. `update.rs`：三个数据频道的 id / 显示名 / 白名单 guard / schema 门控。
3. `startup.rs`：禁用自检的环境变量名与连接/总超时。
4. 全部交互文案（菜单标签、提示语、错误文案）。

已生效的配置项：品牌（标题/版本）、exe 名与核心子目录、更新源 `base_url` 与请求头、`work_root`、`updated_env`。

### 剧本功能待办

见 [`todo.md`](todo.md)，与本交接无依赖；其中「搜索蒸馏配对验收」「教诲窗口级 horizon」「report 主图改 T(n)」影响成绩与复盘链，优先级最高。

## 3. 坑

1. **仓内 git 写**：会话为 ask 模式时写 `.git` 需 `danger-full-access`，且审批易超时——用单动作最短命令重试（`git add <单路径>` / `git commit -m`），合并多步的提权命令多半失败；会话为 `danger-full-access` 时无此限制。
2. **`Remove-Item` 删仓内文件、`rustfmt` 直写文件**在 ask 模式下同样被 ACL 拒（`os error 5`）：删除与格式化需提权；提权不可用时改为手工 `edit` 应用 rustfmt 的 diff。
3. **cargo 写 `Cargo.lock`** 在 ask 模式下被 ACL 拒：手工补/删 lock 条目后 `--locked` 可过；新增 workspace 成员或依赖时需提权跑一次 cargo。
4. **构建 target 必须用 `temp/*`**：`cargo` 在 submodule 内写 `target/` 会被拒（`cargo-build-lock` 拒绝访问）。
5. **新建目录**：`umaai_next/crates/` 下 `New-Item` / Node `mkdir` 在 ask 模式下被拒，只有 `write` 工具能建目录——搬迁文件用「Node 读原文件 → `write` 写入目标路径」。
6. **`cargo fmt --check` 的 diff 走 stdout**（带 ANSI 色）且经 PowerShell 管道/重定向会丢；要拿文件清单就直接读工具返回的 stdout 再剥色解析。
7. **环境性失败**（写 `target/test-tmp` 被拒，非回归）：`test_overlay_file_convention`、`data_load` 的 `test_manifest_version_gate`。跑全量测试时用 `-- --skip` 跳过。
8. **模板是独立 workspace**，改引擎波及模板时用独立 `CARGO_TARGET_DIR` 单独 `check` / `test`。
9. **引擎 deslop 存量 48 条**且 CI job 无 allow，不能当绿门禁看；输出经管道/重定向会丢，前台跑才拿得到汇总行；引擎仓没有 `.deslop-please.allow`，带 `--allow` 会直接报找不到文件。

## 4. 关键入口

| 用途 | 位置 |
|---|---|
| 计划全文（U0–U9 竖切） | `review/engine_port_plan_2026-12-09.md` |
| 引擎精简与零件化方案 | `review/engine_slimming_and_sinking_plan.md` |
| ADR-0007 算法所有权与对照臂 | `umaai_next/docs/adr/已采纳/0007-已采纳-算法所有权下沉与对照臂保留.md` |
| 启动器与配置 | `umaai_next/crates/umaai-launcher/src/{config,app,startup,update,program}.rs` |
| 剧本启动器薄壳 | `crates/matsuri-launcher/src/main.rs`（`CONFIG`） |
| 基线判定与重录 | `umaai_next/crates/umaai-tests/src/baseline.rs` |
| 帧通道与帧来源 | `umaai_next/crates/umaai/src/protocol/channel.rs` |
| 决策流派生 | `umaai_next/crates/umaai-core/src/rng.rs` |
| 剧本 D-ARC 配置/诊断 | `crates/matsuri-core/src/risk_config.rs` |

## 5. 阅读顺序

1. 本文件
2. `git log --oneline -8`（两仓）：`cd9b2ad` / `2ef7707`（U8b–U9 + 运气收口）、`9616942` / `ed7f58c`（启动器下沉 + 复查残项）
3. `review/engine_port_plan_2026-12-09.md` §3.2（竖切序列）与 §P6–P8
