# SimHDL

SimHDL 是一门面向数字芯片（ASIC / FPGA）前端设计的独立硬件描述 DSL（`.shdl`），使用 Rust 实现，核心目标是**在严格显式类型检查与软件化展开的基础上，生成媲美资深工程师手写质量的可读 Verilog-2001 代码**。

## 核心特点

- **无关键字信号声明与类型推断**：彻底移除 `wire`/`reg` 关键字——带 `init` / `next` / `next_when` / `asReg()` 自动识别为真实触发器（`reg`），其余自动识别为组合信号（`wire`）；支持 `acc_sum = sum_lo + sum_hi;` 隐式类型推断（绝无隐式类型转换），并统一将全部信号声明置顶在端口下方。
- **手写级可读 Verilog-2001 与参数保留**：保留标准 Verilog `#(parameter ...)` 参数化模块（同模块多参数例化仅生成一个 `.v`）；前置注释、**同线行尾注释**与 `inst (...)` 例化内注释原样透传；例化后绑定（`u.din = din_wide; u.en = din_wide[0];`）直连端口零多余 `assign`；枚举保留 `localparam` 符号名；零 `_zz_123` 临时信号。
- **按逻辑功能切分 `always` 与自然控制流**：通过 `area` 分组逻辑（支持 `area_name.sig` 外部读取）；内置 `.setWhen(c)` / `.clearWhen(c)` 快捷方法；连续顶层 `if` 驱动同一信号自动归并至同一 `always`（后者覆盖前者），绝不按时钟域合并巨型 `always` 块。
- **全精度算术与显式位宽变换**：`+`/`-` 自动返回 `W + 1` 位防止静默溢出；提供 `.resize(N)`（自动零/符号扩展或截低位）、`.trunc(N)`（截高位）、`.round(N)`（舍入截低位）、`.sat(N)`（饱和截高位）四大显式位宽方法。
- **严格显式检查（六大静态检查）**：类型/位宽与字面量溢出检查、跨块/子模块多驱双位置报错、未驱动与全路径 Latch 检测、模块内及跨子模块组合环检测、基础 CDC 跨时钟域检查、Verilog-2001 保留字与重名冲突检测。
- **编译期软硬件结合**：参数化模块、`for` 循环展开、`gen if` 条件生成、`clog2`/`max`/`min`，以及直接编译期导入外部 `.json` / `.toml` 参数表。

## 文档与示例

- **完整语言语法手册**：[`docs/syntax-reference.md`](docs/syntax-reference.md)
- **设计规格说明书**：[`docs/superpowers/specs/2026-12-16-simhdl-design.md`](docs/superpowers/specs/2026-12-16-simhdl-design.md)
- **典型芯片示例 (`examples/`)**：
  - `examples/acc_counter.shdl` — 握手累加计数器（`Bundle` `master`、具名 `area`、类型推断、`setWhen`/`clearWhen`、同线中文注释与 Verilog `parameter`）
  - `examples/fir_config.shdl` + `examples/fir_cfg.json` — JSON 驱动的有符号 FIR 抽头阵列（`SInt`、自动符号扩展 `.resize`、`+` 自动 `W+1` 位宽推断、`.round` 舍入、`for`、`gen if`）
  - `examples/fsm_ctrl.shdl` — 枚举状态机控制路径（`enum` `localparam`、穷尽 `match`、无关键字信号声明）
  - `examples/cdc_sync.shdl` — 双时钟域 2-FF 同步器（`domain`、`on`、`asReg()` 无复位寄存器、`cdc_sync`）
  - `examples/hierarchy_top.shdl` + `examples/handshake.shdl` — 多文件层次化例化、单参数化子模块多例化、例化内注释保留与零多余 `assign` 直连绑定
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
