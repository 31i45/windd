# Tasks

- [x] Task 1: 清理死代码与遗留兼容层
  - [x] SubTask 1.1: 删除 `src/flasher.rs`，`main.rs` 移除 `mod flasher;` 并改用 `common::is_elevated()`
  - [x] SubTask 1.2: 删除 `src/detect.rs` 中未使用的 `needs_decompression()`
  - [x] SubTask 1.3: 删除 `src/block_device.rs` 中未使用的 `read_exact()` 与 `position()`
  - [x] SubTask 1.4: 移除 `src/dd.rs` 中 `prog_name_static()` 上错误的 `#[allow(dead_code)]`，并删除 `setup_console_utf8()` 里无意义的 `GetConsoleWindow`/`GetStdHandle` 调用与导入
  - [x] SubTask 1.5: 移除无效的 `write_through` 参数链路（`dd.rs` 计算、`io.rs` 传参、`block_device.rs::open` 参数），保持设备始终使用 `NO_BUFFERING | WRITE_THROUGH`
  - [x] SubTask 1.6: 执行 `cargo build --release`，确认本 crate 无 `dead_code`/`unused` 告警
  - [x] SubTask 1.7: 将 setup 专用的 `to_wide()` 从 `common.rs` 下沉到 `setup.rs`，删除两处 `#[allow(dead_code)]`

- [x] Task 2: 修复 ZIP 解压临时文件残留
  - [x] SubTask 2.1: 在 `src/detect.rs` 用带 `Drop` 清理的临时文件读取器返回 zip 解压结果，移除原先返回、随后被丢弃的临时路径
  - [x] SubTask 2.2: 适配 `src/io.rs::open_input` 的新返回类型，保持 `--decompress` 行为不变
  - [x] SubTask 2.3: 用 `.zip` 输入验证运行后 `%TEMP%` 不残留 `windd_<pid>.img`

- [x] Task 3: 迁移功能测试并清理历史产物
  - [x] SubTask 3.1: 基于 `.temp/test_functional.ps1` 新建 `tests/functional.ps1`，把输出目录改为隔离的临时目录并在结束时自动清理，保持 18 项检查不变
  - [x] SubTask 3.2: 删除整个 `.temp/` 目录
  - [x] SubTask 3.3: 删除根目录旧 `windd_setup.exe`
  - [x] SubTask 3.4: 全仓库确认不存在 `release-bundle/`、`dist/`、`releases/` 等历史发布目录
  - [x] SubTask 3.5: 更新 `.gitignore`：保留 `/target`，增加 `/dist/`、`/release-bundle/`、`/releases/`、`*.ilk`、`*.exp`、`*.tmp`

- [x] Task 4: 校正 README 内容
  - [x] SubTask 4.1: 修正功能描述：conv 为 16 个；补充 `cbs`、`oseek`/`iseek`、`--help`/`--version`；说明 `--decompress` 需显式开启、`--verify` 仅支持设备目标
  - [x] SubTask 4.2: 重写 I/O 标志说明，给出“已实现 / 仅接受（no-op）”矩阵，并删除 `direct` 等不实描述
  - [x] SubTask 4.3: 修正 Win32 直写说明：`FILE_FLAG_NO_BUFFERING | FILE_FLAG_WRITE_THROUGH` 对原始设备始终开启，不再声称由 `oflag=sync`/`conv=fsync` 映射
  - [x] SubTask 4.4: 安装章节修正 releases 链接为 `https://github.com/31i45/windd/releases`，说明单文件内嵌安装器及 `--help`
  - [x] SubTask 4.5: 构建章节说明连续构建两次才能嵌入 `windd.exe`，并注明 MSRV 1.77.2
  - [x] SubTask 4.5b: 修复 `build.rs` 的 `rerun-if-changed`（缺失时也声明），使第二次构建真正嵌入 `windd.exe`；从 clean 状态验证安装器体积
  - [x] SubTask 4.6: 依赖表补充 `xz2`、`bzip2`（并核对 `zip` 版本描述）
  - [x] SubTask 4.7: 新增 Testing 小节，说明 `cargo build --release` 后运行 `pwsh -NoProfile -File tests/functional.ps1`

- [x] Task 5: 整理待办与未来计划
  - [x] SubTask 5.1: 在 README 增加 Roadmap / 待办章节，列出现存限制与计划：缺少 CI 与 Rust 测试、部分 I/O 标志未生效、`--verify` 仅设备、ZIP 仅首条目、发布自动化与校验和、代码签名

- [x] Task 6: 最终验证与产物清理
  - [x] SubTask 6.1: 连续执行两次 `cargo build --release`，再运行 `tests/functional.ps1`，确认 18 个用例 / 24 项断言全部通过
  - [x] SubTask 6.2: 执行 `cargo clean`，确认工作区无 `target/` 等编译产物
  - [x] SubTask 6.3: 检查 `git status` 仅包含预期修改，并对 README 与 `Cargo.toml`/`args.rs` 做最终一致性核对

# Task Dependencies

- Task 2 依赖 Task 1（两者都会修改 `src/io.rs`，需避免并发冲突）
- Task 4 与 Task 5 顺序执行（都需要修改 README）
- Task 6 依赖 Task 1、2、3、4、5 全部完成
- Task 3 可与 Task 4/5 并行，但需在 Task 2 完成后进行最终验证
