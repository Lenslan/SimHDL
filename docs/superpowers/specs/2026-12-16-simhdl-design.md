# SimHDL v0.1 设计规格说明书

**日期**：2026-12-16  
**语言 / 编译器**：SimHDL（`.shdl`），使用 Rust 实现  
**目标输出**：高可读性、可综合、纯 Verilog-2001（`.v`）

---

## 1. 设计目标与核心原则

SimHDL 是一门面向数字芯片（ASIC / FPGA）前端设计的独立硬件描述 DSL。它吸取 SpinalHDL 的核心优势（强类型体系、时钟域抽象、软硬件结合的编译期展开、生成期静态检查），同时彻底抛弃 Scala 宿主学习成本与隐式推断魔法，并将**生成 Verilog-2001 的可读性与可维护性**列为最高优先级。

### 四条不可动摇的设计原则

1. **信号声明即硬件语义**：`reg` 永远代表真实触发器（Flip-Flop），`wire` 永远代表组合线网。源码不写 `seq` / `comb` / `assign` 样板关键字。
2. **按逻辑功能切分 `always` 块**：通过 `area` 组织功能逻辑，绝不按时钟域把所有无关寄存器揉进同一个巨型 `always` 块；简单组合逻辑直接生成 `assign`。
3. **严格显式、零隐式魔法**：类型严格区分、位宽严格匹配（仅无位宽整数字面量在安全范围内根据上下文推断）、多时钟域强制显式划区、标识符冲突直接报错（绝不悄悄生成 `_zz_123` 临时信号）。
4. **源码意图直通 Verilog**：保留用户命名、枚举符号（`localparam`）、层级前缀以及全部 `//` 注释，输出代码直接对标资深芯片工程师手写规范。

---

## 2. SimHDL 语言语法与核心语义

### 2.1 文件结构与外部数据导入

```rust
// 导入其他 SimHDL 模块文件（相对当前文件路径）
import "./handshake.shdl";

// 编译期导入外部 JSON 或 TOML 配置表（支持由 Python/Excel 预处理生成）
import "./fir_cfg.json" as cfg;
import "./chip_params.toml" as chip;

// 文件级编译期常量
const NUM_CH: usize = cfg.channels;
```

- 外部 JSON / TOML 数据在编译期解析为只读常量树（`ConstVal`），支持：
  - 字段访问：`cfg.channels`、`cfg.filter.order`
  - 数组索引：`cfg.coeffs[i]`（索引为编译期整数）
  - 数组长度：`cfg.coeffs.len()`（常用于 `for i in 0..cfg.coeffs.len()`）
  - 支持的数据值类型：整数（支持有符号负数，用于 `SInt` 系数）、布尔值（用于 `gen if`）、数组、对象。

### 2.2 类型系统定义

| 类型 | 语法 | 语义与说明 |
|---|---|---|
| 布尔 | `Bool` | 1-bit 逻辑值；`if` 条件与 `&&`/`\|\|`/`!` 仅接受 `Bool` |
| 原始位向量 | `Bits<W>` | `W`-bit 无算术语义位向量；禁止 `+ - * < >` |
| 无符号整数 | `UInt<W>` | `W`-bit 无符号整数 |
| 有符号整数 | `SInt<W>` | `W`-bit 二进制补码有符号整数 |
| 时钟 | `Clock` | 仅用于端口与 `domain` 声明，禁止参与数据运算 |
| 复位 | `Reset(async\|sync, high\|low)` | 显式声明异步/同步与高/低有效极性 |
| 枚举 | `enum Name [: UInt<W>] { ... }` | 未指定 `UInt<W>` 时自动按最小位宽 `max(1, clog2(N))` 编码；引用写 `Name::Variant` |
| 结构体接口 | `bundle Name<...> { field: (in\|out\|master\|slave) Type, ... }` | 端口处用 `master`（原方向）或 `slave`（方向翻转）；支持嵌套 bundle |
| 定长数组 | `Vec<T, N>` | `N` 为编译期正整数；支持常量索引 `v[i]` 与动态索引 `v[idx]` |

### 2.3 模块声明与端口

```rust
// 枚举定义
enum FsmState : UInt<2> {
    Idle = 0,
    Run  = 1,
    Done = 2,
}

// 接口定义
bundle Handshake<W: usize = 8> {
    valid: out Bool,
    ready: in  Bool,
    data:  out UInt<W>,
}

// 模块定义（带默认值的编译期参数）
module AccCounter<WIDTH: usize = 8, MAX_VAL: usize = 100>(
    clk:   in Clock,
    rst_n: in Reset(async, low),
    en:    in Bool,
    din:   in UInt<WIDTH>,
    tx:    master Handshake<WIDTH>,
) {
    ...
}
```

### 2.4 时钟域划分

- 声明语法：
  - 带复位：`domain sys(clk, rst_n);`
  - 无复位：`domain free_run(clk);`（该域下只允许无复位 `reg`）
- 归属规则：
  - **单时钟域模块**：模块内所有 `reg` 与时序逻辑默认归属唯一的 `domain`，无需重复书写时钟与复位。
  - **多时钟域模块**：模块声明 2 个及以上 `domain` 时，**禁止隐式默认域**；所有 `reg` 声明及驱动 `reg` 的 `area`/语句必须显式位于 `on <domain_name> { ... }` 代码块内。

### 2.5 信号声明（`wire` 与 `reg`）

```rust
// 组合线网
wire next_val: UInt<WIDTH>;
wire is_max: Bool = (acc == MAX_VAL);   // 声明并绑定，直接生成 assign

// 触发器（借鉴 SpinalHDL 语义）
reg pipe_raw: UInt<WIDTH>;                              // 无复位寄存器
reg acc:      UInt<WIDTH> init(0);                      // 带复位值寄存器
reg din_d1:   UInt<WIDTH> next(din);                    // 无复位打一拍
reg din_d2:   UInt<WIDTH> next(din_d1) init(0);         // 带复位打一拍
reg din_lat:  UInt<WIDTH> next_when(en, din) init(0);   // 带使能打一拍
```

- `next(...)` / `next_when(...)` 与 `init(...)` 作为可选修饰子句支持任意书写顺序；声明了 `next`/`next_when` 即完整定义了该寄存器的驱动源，后续逻辑中禁止再对其赋值（否则触发多驱错误）。
- `init(...)` 的复位值表达式必须是编译期常量（整数、布尔、枚举项、常量拼接等）；在无复位 `domain` 中使用 `init(...)` 属于编译期错误。

### 2.6 `area` 逻辑分组与语句

```rust
// 具名 area：局部信号在 Verilog 中自动加前缀 acc_ctrl_，逻辑归入独立 always
area acc_ctrl {
    wire is_max: Bool = (acc == MAX_VAL);
    if en {
        if is_max {
            acc = 0;
        } else {
            acc = acc + din;
        }
    }
}

// 匿名 area：仅控制独立 always 切分，不附加前缀
area {
    if en {
        valid_q = true;
    } else if tx.ready {
        valid_q = false;
    }
}

// 顶层直接赋值（无需 assign 关键字）
tx.valid = valid_q;
tx.data  = acc;
```

- 支持的硬件控制语句：
  - 赋值：`lhs = expr;`
  - Bundle 整包连接：`bus_a <> bus_b;`（自动按字段方向完成双向配对赋值）
  - 条件分支：`if cond { ... } else if cond2 { ... } else { ... }`
  - 模式匹配：`match expr { FsmState::Idle => { ... }, FsmState::Run => { ... }, _ => { ... } }`
- `area` 约束：
  - 单个 `area` 内的所有 `reg` 必须属于同一个时钟域（多时钟域下由外层 `on <domain>` 保证）。
  - 同一 `area` 内可同时声明局部 `wire` 和更新 `reg`，后端自动将组合部分与时序部分分块输出在同一 `area` 注释段下，绝不混入同一个 `always`。

### 2.7 编译期软件化生成（元编程）

为彻底区分“编译期结构生成”与“硬件运行时条件选择”，采用完全显式语法：

- **编译期循环展开**：`for i in 0..N { ... }` 与 `for i in 0..=N { ... }`
  - 可出现在模块顶层（展开声明、例化、独立 `area`）或 `area`/控制块内部（在单个 `always` 内展开语句）。
- **编译期条件生成**：`gen if COND { ... } else { ... }`
  - `COND` 必须为编译期布尔常量；未命中的分支不产生任何硬件结构与 Verilog 代码。
- **内置编译期函数**：`clog2(n)`、`max(a, b)`、`min(a, b)`。

### 2.8 子模块例化

```rust
wire mid_bus: Handshake<WIDTH>;

// 方式 1：例化时内联绑定端口
inst u_acc = AccCounter<WIDTH, 100>(
    clk   = clk,
    rst_n = rst_n,
    en    = en,
    din   = din,
    tx    <> mid_bus,
);

// 方式 2：也可在模块体中引用子模块端口进行连线
// u_acc.en = en;
// u_acc.tx <> mid_bus;
```

- 子模块的每个 `in` 端口（及 `master`/`slave` 中的输入方向字段）必须在内联参数或模块体中被驱动且仅被驱动一次；输出端口可作为表达式右值读取或通过 `<>` 连接。

### 2.9 表达式与运算符优先级

按从高到低优先级排列：

1. 字面量（`0`, `100`, `0xFF`, `0b1010`, `true`, `false`, `8'hFF`, `4'b1010`, `8'sd5`, `-8'sd5`）、枚举值（`State::Idle`）、拼接 `{a, b}`、复制 `{4{a}}`、括号 `(expr)`、函数调用 `clog2(x)` / `cdc_sync(x)`
2. 后缀访问：字段 `a.f`、索引 `a[i]`、切片 `a[hi:lo]`、显式方法调用 `.as_bits()` / `.as_uint()` / `.as_sint()` / `.as_bool()` / `.zext(N)` / `.sext(N)` / `.trunc(N)` / `.resize(N)` / `.add_ext(b)` / `.sub_ext(b)`
3. 一元运算：`!`（逻辑非，`Bool`）、`~`（按位取反）、`-`（算术取负，`SInt`）
4. 乘法：`*`
5. 加减：`+`, `-`
6. 移位：`<<`, `>>`
7. 大小比较：`<`, `<=`, `>`, `>=`
8. 相等比较：`==`, `!=`
9. 按位与：`&`
10. 按位异或：`^`
11. 按位或：`|`
12. 逻辑与：`&&`
13. 逻辑或：`||`
14. 条件表达式（三目）：`cond ? then_expr : else_expr`

---

## 3. 位宽推导规则与编译期静态检查

### 3.1 严格类型与位宽规则

1. **禁止隐式跨类型转换**：`Bool`、`Bits<W>`、`UInt<W>`、`SInt<W>`、`enum` 之间必须使用显式方法转换。
2. **加减法（`+`, `-`）**：左右操作数须同类型（`UInt` 或 `SInt`）且等宽 `W`，结果为 `W` 位；全精度进位/借位使用 `a.add_ext(b)` / `a.sub_ext(b)`，返回 `W + 1` 位。
3. **乘法（`*`）**：同为 `UInt` 或同为 `SInt`，`W1 * W2` 返回 `W1 + W2` 位。
4. **移位（`<<`, `>>`）**：左操作数为 `Bits<W>`/`UInt<W>`/`SInt<W>`，右操作数为编译期非负常量或 `UInt<K>`，结果保持 `W` 位（`Bits`/`UInt` 为逻辑移位，`SInt` 为算术右移）。常量移位量 `>= W` 时报错。
5. **按位与比较**：`& | ^` 与 `== != < <= > >=` 要求两侧同类型且等宽；比较结果恒为 `Bool`。
6. **切片与拼接**：
   - `a[hi:lo]` 要求 `hi`、`lo` 为编译期常量且 `W > hi >= lo`，统一返回 `Bits<hi - lo + 1>`。
   - `a[idx]`：常量索引要求 `idx < W`，动态索引要求 `idx` 为 `UInt`，统一返回 `Bool`。
   - `{a, b, ...}` 与 `{N{a}}` 要求子表达式有明确位宽，统一返回 `Bits<sum>`。
7. **无位宽整数字面量安全推断**：
   - 在赋值目标、二元运算对端、三目分支、`match` 模式中，若上下文有唯一确定的 `UInt<W>` / `SInt<W>` / `Bits<W>` 类型，自动定型并做**严格范围溢出检查**（`UInt<W>` 须满足 `0 <= v < 2^W`，`SInt<W>` 须满足 `-2^(W-1) <= v < 2^(W-1)`，`Bits<W>` 须满足 `0 <= v < 2^W`）。
   - 无上下文处（如 `{0, a}`）必须使用显式位宽字面量（如 `{2'b00, a}`），否则报错。
8. **显式位宽调整方法**：
   - `.zext(N)`：适用于 `Bits`/`UInt`，要求 `N >= W`（高位补零）。
   - `.sext(N)`：适用于 `SInt`，要求 `N >= W`（符号位扩展）。
   - `.trunc(N)`：适用于 `Bits`/`UInt`/`SInt`，要求 `N <= W`（显式截断低 `N` 位）。
   - `.resize(N)`：适用于 `Bits`/`UInt`/`SInt`，支持任意 `N >= 1`（自动零/符号扩展或显式截断）。

### 3.2 六大生成期静态检查

每条诊断均携带 `.shdl` 文件路径、行号、列号与源码高亮片段，多位置冲突（如多驱）同时标注全部冲突源。

| 编号 | 检查项 | 级别 | 触发条件与精确行为 |
|---|---|---|---|
| `E1xx` | 类型与位宽检查 | Error | 类型不匹配、位宽不匹配、字面量溢出、切片越界、移位超宽、动态数组索引位宽不足或超界警告 |
| `E2xx` | 多驱检测（Multi-Driver） | Error | 同一信号（精确到扁平化后的 Bundle 字段及 Vec 常量索引元素）被超过 1 个独立逻辑块（不同 `area`、顶层语句、子模块输出、`next` 声明）驱动。同一 `area` 内允许“先写默认值 + 后用 `if`/`match` 覆盖” |
| `E3xx` | 未驱动与 Latch 检测 | Error | 任意 `wire` 或 `out` 端口未被驱动；或组合逻辑控制流中存在未给该 `wire` 赋值的路径（如 `if` 缺 `else` 且无前置默认值、`match` 未穷尽且无 `_` 分支）。`reg` 缺省路径视为合法保持原值 |
| `E4xx` | 组合环检测（Comb Loop） | Error | 以 `reg` 为边界建立模块内与跨子模块实例的组合依赖有向图，使用 DFS/Tarjan 检测强连通环，报错时打印完整信号环路链（如 `a -> b -> c -> a`） |
| `E5xx` | 基础 CDC 跨时钟域检查 | Error | 追踪每个 `reg` 及其组合扇出信号的时钟域标签；若 `domain A` 的信号未经显式 `cdc_sync(expr)` 标记直接流入 `domain B` 的 `reg` 采样表达式（或使能/条件），直接报错 |
| `E6xx` | 方向、域与命名合法性 | Error / Warn | 驱动 `in` 端口或未驱动子模块 `in` 端口（Error）；多时钟域模块中 `reg` 未包裹在 `on <domain>` 内（Error）；在无复位 `domain` 中声明带 `init(...)` 的寄存器（Error）；展开后 Verilog 标识符重名或命中 Verilog 保留字（Error）；同一 `area` 混用有复位与无复位 `reg` 时自动拆块并输出提示（Warn） |

---

## 4. Verilog-2001 可读性生成规范

### 4.1 命名与展开规则

- **原名保留**：模块名、端口名、顶层信号名与 `.shdl` 源码完全一致。
- **参数特化命名**：同一模块仅以一种参数组合实例化（或作为顶层模块）时保持原名；同一构建中以多组不同参数实例化时，为不同特化生成简洁可读后缀（如 `AccCounter_W16_M200`）。
- **Bundle 扁平化**：递归按 `<name>_<field>` 展开（如 `tx.valid` → `tx_valid`，`axi.aw.addr` → `axi_aw_addr`）。
- **Vec 展开**：
  - 模块内部标量数组 `Vec<UInt<W>, N>` → 生成原生 Verilog-2001 二维数组 `reg [W-1:0] name [0:N-1];`（支持综合工具识别寄存器堆/RAM，支持动态读 `name[raddr]` 与动态写 `name[waddr] <= wdata;`；带 `init(...)` 时复位分支展开逐项复位）。
  - 模块端口数组或 `Vec` of `Bundle` → 展开为 `<name>_0`, `<name>_1`, ..., `<name>_{N-1}`；动态索引读取自动生成清晰的 `case (idx)` 组合块。
- **具名 `area` 局部命名**：`area foo` 内部声明的信号统一命名为 `foo_<sig>`。
- **枚举 `localparam`**：模块顶部集中生成 `localparam [W-1:0] <ENUM_UPPER>_<VARIANT_UPPER> = <W>'d<val>;`，逻辑中始终使用符号常量，绝不出现魔数。
- **零 `_zz_` 临时线**：不允许编译器为重名或表达式拆解偷偷生成 `_zz_123` 式匿名信号。

### 4.2 逻辑块到 Verilog 语句的确定性映射

对每个 `area`（以及顶层独立语句）执行确定性降级：

1. **简单组合逻辑 → `assign`**：
   - `wire x: T = expr;` 且 `x` 未在其他控制流分支中被赋值 → `assign x = expr;`。
   - 顶层或 `area` 顶层无条件单次赋值 `lhs = expr;`（支持三目 `cond ? a : b`）且 `lhs` 为 `wire`/`out` → `assign lhs = expr;`。
2. **分支组合逻辑 → 独立 `always @(*)`**：
   - 含 `if`/`match` 语句或“默认值 + 条件覆盖”的 `wire` 赋值集合，按当前 `area` 生成一个独立 `always @(*)`；对应内部信号在 Verilog 中自动声明为 `reg`（若是 `out` 端口，在 Verilog-2001 模块头直接声明为 `output reg` 或保留 `output wire` + 内部 `reg` 连线——为保持端口统一简洁，组合输出的端口统一 `output reg` 声明，连续赋值输出的端口声明为 `output wire`）。
3. **时序逻辑 → 独立 `always @(posedge ...)`**：
   - 同一 `area` 内属于同一时钟域且复位属性一致（均有 `init` 或均无 `init`）的 `reg` 赋值，生成一个独立 `always` 块：
     - `Reset(async, low)`：`always @(posedge clk or negedge rst_n) begin if (!rst_n) begin ... end else begin ... end end`
     - `Reset(async, high)`：`always @(posedge clk or posedge rst) begin if (rst) begin ... end else begin ... end end`
     - `Reset(sync, low)`：`always @(posedge clk) begin if (!rst_n) begin ... end else begin ... end end`
     - `Reset(sync, high)`：`always @(posedge clk) begin if (rst) begin ... end else begin ... end end`
     - 无复位：`always @(posedge clk) begin ... end`
   - 复位分支**仅复位该 `always` 块内实际被赋值的寄存器**。
4. **打拍寄存器（`next` / `next_when`）**：
   - 每个声明独立生成一个紧凑的 `always` 块，一目了然。
5. **编译期 `for` 循环**：
   - 包裹 `area` 时，展开为带 `// [i = k]` 注释的多个清晰独立逻辑块；位于 `area` 内部时，在该块内顺序展开语句。

### 4.3 文件排版、注释透传与 Lint 洁癖细节

单个 `.v` 文件按固定手写 RTL 顺序输出：

1. 文件头（源文件路径与参数摘要，不含变动时间戳以保证 Git diff 干净）+ 模块前置注释
2. `module` 端口声明（方向、`wire`/`reg`、位宽、端口名四列对齐）
3. `localparam` 枚举与常量区
4. 顶层内部 `wire` / `reg` 声明区（逐条保留源码 `//` 注释，列对齐）
5. 各逻辑功能区（每个具名 `area` 输出清晰分隔标题注释，块内依次输出局部声明、`assign`/`always @(*)`、`always @(posedge ...)`；语句级与分支级 `//` 注释原样跟随）
6. 子模块例化区（统一命名端口连接 `.port (sig)`，列对齐）
7. `endmodule`

**Verilog-2001 语义安全细节**：
- 所有数字字面量输出精确位宽（`8'd0`、`1'b0`、`8'hFF`、`-8'sd5`），杜绝 EDA width-mismatch 警告。
- `SInt` 信号声明带 `signed` 关键字；在切片/拼接转有符号或运算混合边界处显式加 `$signed(...)`，保证综合器按二进制补码正确综合。
- 输出模式：默认一模块一文件（`<OutDir>/<ModuleName>.v`），支持 `--filelist` 生成 `filelist.f` 与 `--single-file` 合并输出。

---

## 5. Rust 编译器架构与模块划分

采用单 Rust Crate（库 `simhdl` + CLI 二进制 `simhdl`），核心第三方依赖保持精简：`clap`、`serde`、`serde_json`、`toml`。

### 5.1 编译流水线

```text
.shdl 源码 (+ .json/.toml 配置)
  │
  ▼ [lexer.rs + parser.rs]  手写词法/递归下降 + Pratt 解析（捕获 // 注释 Trivia）
AST（含 Span 与前置注释）
  │
  ▼ [loader.rs]             多文件 import 解析、依赖图检查、JSON/TOML 加载
Program AST + ConstTables
  │
  ▼ [elaborate/]            参数特化、const/for/gen-if 求值展开、Bundle 扁平化、
  │                         类型与位宽严格推导、Area 组合/时序投影
Structured RTL-IR（ir.rs：完整保留 Area、控制流树、时钟域、注释）
  │
  ▼ [analyze/]              六大静态检查（多驱/未驱/Latch/组合环/CDC/命名冲突）
Verified RTL-IR（或带精准 Span 的 Diagnostic 列表）
  │
  ▼ [codegen/verilog.rs]    Verilog-2001 Pretty Emitter
高质量 .v 文件 (+ 可选 filelist.f)
```

### 5.2 目录结构与模块职责

```text
D:\rust-proj\SimHDL\
├── Cargo.toml
├── src/
│   ├── main.rs            # CLI 入口：simhdl check / simhdl build
│   ├── lib.rs             # 公共编译 API：compile_file / compile_str
│   ├── span.rs            # FileId, Span, SourceMap（行/列反查）
│   ├── diag.rs            # Diagnostic, DiagnosticBag, 源码片段渲染器（支持多 Span 标签）
│   ├── lexer.rs           # 词法分析器（支持 8'hFF / 8'sd5、保留 // 注释）
│   ├── ast.rs             # AST 节点定义（携带 Span 与 Vec<String> 注释）
│   ├── parser.rs          # 手写递归下降 + Pratt 优先级解析器
│   ├── loader.rs          # 相对路径 import 加载、防循环引用、JSON/TOML → ConstVal
│   ├── elaborate/
│   │   ├── mod.rs         # 模块特化缓存与展开主流程
│   │   ├── types.rs       # ResolvedType、EnumDef、BundleDef、位宽计算
│   │   ├── eval.rs        # 编译期 ConstVal 引擎（算术、clog2/max/min、JSON 访问）
│   │   └── lower.rs       # AST → Structured RTL-IR、类型/位宽推导、Area 投影拆块
│   ├── ir.rs              # Structured RTL-IR（ModuleIr, PortIr, SignalIr, AreaIr, StmtIr, ExprIr）
│   ├── analyze/
│   │   ├── mod.rs         # 静态分析调度入口
│   │   ├── drivers.rs     # 多驱检测、未驱动检测、控制流全路径 Latch 检测
│   │   ├── comb_loop.rs   # 模块内与跨子模块组合环检测（DFS/Tarjan 输出环路链）
│   │   ├── cdc.rs         # 时钟域标签传播与跨时钟域违例检查（支持 cdc_sync）
│   │   └── names.rs       # Verilog-2001 保留字与展开标识符冲突检查
│   └── codegen/
│       ├── mod.rs         # 输出调度（多文件 / --single-file / --filelist）
│       └── verilog.rs     # Verilog-2001 格式化输出器
├── examples/              # 典型数字芯片示例（握手累加器、多通道 JSON 路由、同步器等）
└── tests/                 # 端到端集成测试、错误诊断测试、Golden Verilog 快照测试
```

### 5.3 CLI 接口

```bash
# 仅做解析、展开与全部静态检查（适合日常验证与 CI）
simhdl check <entry.shdl> [--top <ModuleName>]

# 编译检查并生成可读 Verilog-2001
simhdl build <entry.shdl> -o <out_dir> [--top <ModuleName>] [--single-file] [--filelist]
```

- 退出码：无 Error 时返回 `0`（仅 Warn 仍正常生成代码并在 stderr 打印警告）；存在任意 Error 时返回非 `0` 且不写出残缺 `.v` 文件。

---

## 6. 验证与测试策略

1. **前端与求值单元测试**：覆盖硬件位宽字面量、`//` 注释绑定、编译期 `const` / `for` / `gen if`、JSON & TOML 读取、所有运算符位宽规则与显式转换方法。
2. **静态检查负面测试**：为 `E1xx`～`E6xx` 每一类错误（跨类型混用、位宽不匹配、字面量溢出、切片越界、跨块多驱、组合缺分支 Latch、模块内及跨子模块组合环、跨时钟域 CDC、Verilog 保留字与重名冲突）建立断言用例，验证错误码、描述与精确行列号。
3. **Golden Verilog 可读性快照测试**：覆盖 6 个典型芯片场景：
   - 握手累加计数器（`Bundle` `master`/`slave`、具名/匿名 `area`、注释直通）
   - JSON/TOML 驱动的参数化多通道配置模块（`for` 展开 + `gen if` + 外部系数表）
   - 枚举状态机控制路径（`enum` `localparam` + `match` 穷尽检查）
   - 有符号算术与位宽扩展单元（`SInt`、`signed`、`$signed`、`.sext`/`.add_ext`）
   - 双时钟域双触发器同步器（`on domain` + `cdc_sync`）
   - 多层级子模块例化与 `<>` 整包连线
4. **外部 EDA 语法校验（可选联动）**：测试框架自动探测本机是否存在 `iverilog` 或 `verilator`，若存在则自动对全部生成的 Golden `.v` 执行 `-g2001` 标准语法编译校验；未安装时纯 Rust 测试集独立全绿。

---

## 7. v0.1 边界与后续演进（v0.2+）

为保证 v0.1 架构纯净、实现扎实，以下内容明确留待后续版本：
- 专用 `fsm` 状态机语法糖（v0.1 已可用 `enum` + `reg` + `match` 优雅编写）
- 内置标准 IP 库（`Stream` 管道、`SyncFifo`/`AsyncFifo`、`AXI4-Lite` 等）
- SystemVerilog（IEEE 1800）后端切换
- LSP 语言服务与 VSCode 语法高亮插件
