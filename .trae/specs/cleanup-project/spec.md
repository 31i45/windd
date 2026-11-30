# 项目清理与文档整理 Spec

## Why

仓库经过多轮重构（main.rs 拆分、错误枚举化、Win32 原生枚举等）后，仍留有不再使用的兼容层、未被调用的 API、临时测试产物和旧构建产物；README 与当前实现存在多处不一致（conv 符号数量、I/O 标志支持范围、依赖列表、安装/构建方式），并且没有集中记录待办与未来计划。需要让目录、代码和文档回到与当前实现一致的状态。

## What Changes

- 删除遗留/未使用代码：`flasher` 兼容层、`detect::needs_decompression`、`WindowsBlockDevice::read_exact` / `position`、错误的 `#[allow(dead_code)]`、无效的 `write_through` 参数链路及无意义句柄调用。
- 修复运行时临时文件泄漏：`.zip` 解压产生的 `%TEMP%\windd_<pid>.img` 在读取结束后自动删除。
- 保留有价值的功能测试：把 `.temp/test_functional.ps1` 迁移为 `tests/functional.ps1`，使用隔离临时目录并自动清理。
- 清理文件与构建产物：删除 `.temp/`、根目录旧 `windd_setup.exe`、`target/` 编译产物；确认并防止 `release-bundle/`、`dist/`、`releases/` 等历史发布目录残留。
- 更新 `.gitignore`，覆盖构建与发布过程产物。
- 校正 README：操作数与 conv 数量、I/O 标志支持矩阵、Win32 直写语义、安装/卸载、单文件内嵌构建、依赖列表、Testing 说明。
- 新增 README 的 Roadmap / 待办章节：汇总已知限制与后续计划。

不涉及 CLI 行为变更，无 **BREAKING** 变更。

## Impact

- Affected specs: `dd` 兼容 CLI（行为不变）；构建与发布流程；项目文档。
- Affected code:
  - 删除：[flasher.rs](file:///d:/VSCode/windd/src/flasher.rs)
  - 修改：[main.rs](file:///d:/VSCode/windd/src/main.rs)、[dd.rs](file:///d:/VSCode/windd/src/dd.rs)、[io.rs](file:///d:/VSCode/windd/src/io.rs)、[block_device.rs](file:///d:/VSCode/windd/src/block_device.rs)、[detect.rs](file:///d:/VSCode/windd/src/detect.rs)
  - 新增：`tests/functional.ps1`
  - 修改：[README.md](file:///d:/VSCode/windd/README.md)、[.gitignore](file:///d:/VSCode/windd/.gitignore)

## ADDED Requirements

### Requirement: 仓库目录只保留当前实现所需内容

仓库 SHALL NOT 包含过期发布包、临时测试产物或旧构建产物；源码、构建脚本、文档与可复现的测试脚本之外的生成物不得留在工作区。

#### Scenario: 清理后检查工作区

- **WHEN** 完成清理并执行 `git status --ignored` 与目录遍历
- **THEN** 工作区只存在受版本控制的源码/文档，以及 `tests/functional.ps1`；不存在 `.temp/`、根目录 `windd_setup.exe`、`target/`、`release-bundle/`、`dist/`、`releases/` 等生成物

### Requirement: 代码中不存在遗留死代码与兼容层

代码 SHALL 只保留被实际引用的模块、函数与参数；不得以兼容层或 `#[allow(dead_code)]` 掩盖未使用代码。

#### Scenario: 构建无相关告警

- **WHEN** 执行 `cargo build --release`
- **THEN** 本 crate 不产生 `dead_code` / `unused` 类告警，且 `flasher::`、`needs_decompression`、`read_exact`、`position` 等旧符号不再被引用

### Requirement: 解压临时文件自动清理

使用 `--decompress` 处理 `.zip` 输入时，解压到系统临时目录的文件 SHALL 在读取结束或出错后自动删除，不得残留 `windd_*.img`。

#### Scenario: ZIP 解压后临时目录干净

- **WHEN** 对 `.zip` 镜像执行一次 `--decompress` 写入（成功或失败）
- **THEN** 系统临时目录中不残留该进程创建的 `windd_<pid>.img`

### Requirement: 功能测试可复现

项目 SHALL 提供可复现的功能测试脚本，覆盖现有 18 项 dd 行为检查，并能在任意工作目录下按文档说明运行。

#### Scenario: 运行功能测试

- **WHEN** 先执行 `cargo build --release`，再执行 `pwsh -NoProfile -File tests/functional.ps1`
- **THEN** 18 项测试全部通过，且测试不污染仓库目录

### Requirement: README 与实现保持一致

README SHALL 准确描述当前实现，包括操作数、conv 符号、I/O 标志支持状态、Win32 直写行为、安装/卸载、构建步骤、依赖与测试方式。

#### Scenario: 文档一致性检查

- **WHEN** 对照 `src/args.rs`、`src/setup.rs`、`Cargo.toml` 阅读 README
- **THEN** conv 数量为 16，依赖表包含 `xz2`/`bzip2`/`zip`，安装与构建说明与实现一致，releases 链接指向 `https://github.com/31i45/windd/releases`

### Requirement: 待办与未来计划集中记录

README SHALL 包含 Roadmap / 待办章节，列出现存限制（如部分 I/O 标志仅接受未生效、`--verify` 仅支持设备、`.zip` 仅取首个条目、缺少 CI）及后续计划。

#### Scenario: 查阅未来计划

- **WHEN** 打开 README 的 Roadmap 章节
- **THEN** 可看到与当前代码一致的待办事项，而非已完成的旧任务

## MODIFIED Requirements

### Requirement: 安装与构建说明

README 的安装章节 SHALL 说明 `windd_setup.exe` 为单文件分发（内部嵌入 `windd.exe`），安装到 `C:\Program Files\windd`、创建 `dd.exe` 硬链接、写入系统 PATH；构建章节 SHALL 说明需要连续构建两次才能把 `windd.exe` 嵌入安装器，并注明 MSRV 1.77.2。

### Requirement: I/O 标志说明

README SHALL 明确区分已实现与仅为 GNU 兼容而接受的 I/O 标志：
- 已实现：`iflag=fullblock,skip_bytes,count_bytes`、`oflag=append,seek_bytes`
- 原始设备始终使用 `FILE_FLAG_NO_BUFFERING | FILE_FLAG_WRITE_THROUGH`；`direct`/`dsync`/`sync`、`conv=fsync`/`fdatasync` 等不再声称会切换设备打开方式
- 仅接受、尚未生效：`nonblock`、`noatime`、`nocache`、`noctty`、`nofollow`、`directory`

## REMOVED Requirements

### Requirement: flasher 兼容层

**Reason**: `is_elevated()` 已迁移到 `common.rs`，`flasher.rs` 仅剩 `pub use` 转发，属于过时兼容层。
**Migration**: `main.rs` 直接调用 `common::is_elevated()`，删除 `mod flasher;` 与文件。

### Requirement: 未使用的辅助 API

**Reason**: `detect::needs_decompression`、`WindowsBlockDevice::read_exact`、`WindowsBlockDevice::position` 没有调用方，仅靠 `#[allow(dead_code)]` 隐藏。
**Migration**: 直接删除；如未来需要，再按实际调用点重新引入。

### Requirement: 旧构建产物与临时目录

**Reason**: `.temp/`、根目录 `windd_setup.exe`、`target/` 是历史测试/构建过程产物，不属于源码交付物。
**Migration**: 测试脚本迁移到 `tests/functional.ps1` 后删除 `.temp/`；安装器与二进制由 `cargo build --release` 重新生成；通过 `.gitignore` 防止再次进入版本库。
