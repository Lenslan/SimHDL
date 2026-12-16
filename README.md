# SimHDL

SimHDL 是一门面向数字芯片（ASIC / FPGA）前端设计的独立硬件描述 DSL（`.shdl`），使用 Rust 实现，核心目标是**在严格显式类型检查与软件化展开的基础上，生成媲美资深工程师手写质量的可读 Verilog-2001 代码**。

## 核心特点

- **信号声明即硬件语义**：`reg` 永远是真实触发器（`init` / `next` / `next_when`），`wire` 永远是组合线网，无需书写 `seq`/`comb`/`assign` 样板。
- **按逻辑功能切分 `always`**：通过 `area` 分组逻辑，绝不按时钟域合并巨型 `always` 块；简单组合逻辑自动生成 `assign`，分支组合逻辑自动生成独立 `always @(*)`。
- **源码注释直通与清晰命名**：`//` 注释原样透传到生成的 `.v` 文件对应位置；枚举保留 `localparam` 符号名；零 `_zz_123` 临时信号。
- **严格显式检查（六大静态检查）**：类型/位宽与字面量溢出检查、跨块多驱双位置报错、未驱动与全路径 Latch 检测、模块内及跨子模块组合环检测、基础 CDC 跨时钟域检查、Verilog-2001 保留字与重名冲突检测。
- **编译期软硬件结合**：参数化模块、`for` 循环展开、`gen if` 条件生成、`clog2`/`max`/`min`，以及直接编译期导入外部 `.json` / `.toml` 参数表。

## 文档与示例

- **完整语言语法手册**：[`docs/syntax-reference.md`](docs/syntax-reference.md)
- **设计规格说明书**：[`docs/superpowers/specs/2026-12-16-simhdl-design.md`](docs/superpowers/specs/2026-12-16-simhdl-design.md)
- **典型芯片示例 (`examples/`)**：
  - `examples/acc_counter.shdl` — 握手累加计数器（`Bundle` `master`、具名/匿名 `area`、中文注释直通）
  - `examples/fir_config.shdl` + `examples/fir_cfg.json` — JSON 驱动的有符号 FIR 抽头阵列（`SInt`、`for`、`gen if`）
  - `examples/fsm_ctrl.shdl` — 枚举状态机控制路径（`enum` `localparam`、穷尽 `match`）
  - `examples/cdc_sync.shdl` — 双时钟域 2-FF 同步器（`domain`、`on`、`cdc_sync`）
  - `examples/hierarchy_top.shdl` + `examples/handshake.shdl` — 多文件层次化例化、同模块双参数特化与 `<>` 整包连线
  - `examples/reg_file.shdl` — 原生 2D `Vec` 寄存器堆

## 快速开始

```bash
# 运行全部测试
cargo test

# 仅执行语法、展开与六大静态检查
cargo run -- check examples/acc_counter.shdl

# 生成高可读性 Verilog-2001（默认一模块一文件，并生成依赖序 filelist.f）
cargo run -- build examples/hierarchy_top.shdl -o build --filelist

# 合并输出为单个 Verilog 文件
cargo run -- build examples/hierarchy_top.shdl -o build --single-file
```
