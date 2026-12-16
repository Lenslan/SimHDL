# SimHDL v0.1 语言语法参考手册

> SimHDL 是一门面向数字芯片（ASIC / FPGA）前端设计的独立硬件描述 DSL（文件扩展名 `.shdl`），以**严格显式类型检查**和**手写级可读 Verilog-2001 生成**为核心目标。

---

## 目录

1. [核心心智模型（与 Verilog / SpinalHDL 对照）](#1-核心心智模型与-verilog--spinalhdl-对照)
2. [词法规则：注释、关键字与字面量](#2-词法规则注释关键字与字面量)
3. [文件结构与导入（`import`）](#3-文件结构与导入import)
4. [数据类型系统](#4-数据类型系统)
5. [模块定义与参数化（`module`）](#5-模块定义与参数化module)
6. [时钟域划分（`domain` / `on`）](#6-时钟域划分domain--on)
7. [无关键字信号声明与类型推断](#7-无关键字信号声明与类型推断)
8. [逻辑分组（`area`）与硬件语句](#8-逻辑分组area与硬件语句)
9. [子模块例化（`inst`）](#9-子模块例化inst)
10. [编译期元编程（`const` / `for` / `gen if`）](#10-编译期元编程const--for--gen-if)
11. [表达式、运算符优先级与内置方法](#11-表达式运算符优先级与内置方法)
12. [Verilog-2001 生成映射速查](#12-verilog-2001-生成映射速查)
13. [诊断错误码与警告码速查表](#13-诊断错误码与警告码速查表)
14. [CLI 使用手册](#14-cli-使用手册)
15. [完整 EBNF 语法速览](#15-完整-ebnf-语法速览)

---

## 1. 核心心智模型（与 Verilog / SpinalHDL 对照）

| 概念 | Verilog-2001 | SimHDL v0.1 |
|---|---|---|
| 信号声明 | 必须手写 `wire` / `reg`，且 `always @(*)` 内组合信号还必须写成 `reg` | **零 `wire`/`reg` 关键字**：带 `init`/`next`/`next_when`/`asReg()` 自动判定为触发器（`reg`），其余自动判定为组合信号（`wire`）；支持单值绑定 `x = expr;` 隐式类型推断 |
| 信号定义位置 | 习惯集中在端口列表下方统一定义 | 生成 Verilog 时自动将全部内部信号声明**统一聚合在模块端口下方**，按列对齐，绝不散落在逻辑旁 |
| 赋值语法 | `assign` / `=` / `<=` 三套语法易混 | **统一写 `=`**；Bundle 整包双向连接写 `<>`；常用置位/清零支持 `.setWhen(c)` / `.clearWhen(c)` |
| `always` 切分与覆盖 | 手工拆分，容易漏复位或写错多驱 | 按逻辑功能 `area` 独立切分；连续顶层控制流（如相邻多个 `if`）自动归并至同一 `always`（后者覆盖前者），跨块与子模块冲突仍严格报 `E201` |
| 算术与位宽 | 弱类型，静默截断/补零，有符号易污染 | **严格显式**：`+`/`-` 默认返回 **`W + 1` 位**保留进/借位；提供 `.resize`/`.trunc`/`.round`/`.sat` 四大显式位宽变换，禁止隐式跨类型转换 |
| 参数化模块 | `module #(parameter ...)` | 兼容 Verilog-2001 `parameter` 的泛型模块直接保留单个参数化 `.v` 模块，零冗余复制文件 |
| 注释布局 | 手写保留 | 前置 `//` 注释与**同线行尾 `//` 注释**原样保持在对应位置，例化块内注释亦完整透传 |

---

## 2. 词法规则：注释、关键字与字面量

### 2.1 注释规则

- **前置行注释 `// ...`（直通到 Verilog）**：
  写在模块、枚举、枚举项、Bundle、Bundle 字段、端口、`const`、信号声明、`inst`、`area`、语句、`if`/`else if`/`else` 分支、`match` 分支之前，以及 `inst (...)` 例化参数表内部的 `//` 注释（含被注释掉的端口绑定），均自动透传到生成的 Verilog-2001 对应位置。
- **同线行尾注释 `// ...`（保持在同一行）**：
  写在端口声明、信号声明、赋值语句末尾同一行的 `//` 注释，在生成的 Verilog 中**严格保持在同一行末尾**，并与同组声明对齐，不会错位落到下一行。
- **块注释 `/* ... */`（仅源码内部注释）**：
  编译期跳过，不会输出到生成的 `.v` 文件中。

```rust
clk:   in Clock,             // 系统时钟（生成在 Verilog 同一行）
rst_n: in Reset(async, low), // 异步低有效复位（生成在 Verilog 同一行）
// 8-bit 通道使能与输入（独立行注释保留在端口上方）
en:    in Bool,

/* 这条块注释仅留在 .shdl 源码中，不会输出到 .v */
```

### 2.2 标识符与保留关键字

- 标识符匹配 `[A-Za-z_][A-Za-z0-9_]*`；单独的 `_` 保留用作 `match` 通配模式。
- 标识符不能与 SimHDL 关键字冲突，展开后的 Verilog 名称也不能命中 IEEE 1364-2001 Verilog 保留字（编译期报 `E605`）。
- `asReg`、`setWhen`、`clearWhen`、`cdc_sync` 为上下文语法/内置方法，不属于保留关键字。

**全部 36 个 SimHDL 关键字：**

| 分类 | 关键字 |
|---|---|
| 顶层与模块 | `import`, `as`, `const`, `enum`, `bundle`, `module`, `inst` |
| 方向与接口 | `in`, `out`, `master`, `slave` |
| 时钟域与分组 | `domain`, `on`, `area` |
| 触发器子句 | `init`, `next`, `next_when` |
| 控制流与元编程 | `for`, `gen`, `if`, `else`, `match` |
| 内置类型与属性 | `usize`, `Bool`, `Bits`, `UInt`, `SInt`, `Vec`, `Clock`, `Reset`, `async`, `sync`, `high`, `low` |
| 布尔字面量 | `true`, `false` |

### 2.3 字面量

#### 布尔字面量
- `true`（生成 `1'b1`）、`false`（生成 `1'b0`）。

#### 无位宽整数字面量（上下文安全推断）
- 支持十进制（`0`, `100`, `1_000`）、十六进制（`0xFF`, `0X1a_2b`）、二进制（`0b1010_0101`）、八进制（`0o77`），支持下划线 `_` 分隔。
- 允许带一元负号（如 `-12`），用于 `SInt` 赋值/运算或编译期常量。
- **规则**：仅在目标类型/位宽唯一确定的上下文中自动定型（如赋值右侧、二元运算对端、`init(...)`、三目分支、`match` 分支），并做**严格范围溢出检查**（`E103`）；在无上下文处（如拼接 `{0, a}`）会报 `E104`，必须改用带位宽字面量。

#### 带位宽硬件字面量（类 Verilog 语法）
格式：`<十进制位宽>'[s|S]<进制><数值>`，其中进制支持 `b`/`B`（二进制）、`o`/`O`（八进制）、`d`/`D`（十进制）、`h`/`H`（十六进制），数值内可用 `_` 分隔。

```rust
1'b0        // 1-bit 无符号二进制
4'b10_10    // 4-bit 无符号二进制
8'd100      // 8-bit 无符号十进制
8'hFF       // 8-bit 无符号十六进制
8'o77       // 8-bit 无符号八进制
8'sd5       // 8-bit 有符号十进制 (+5, 类型 SInt<8>)
-8'sd128    // 8-bit 有符号最小值 (-128, 类型 SInt<8>, 生成 8'sh80)
```

- **类型规则**：
  - 带 `s`/`S` 标记的字面量类型为 `SInt<W>`（严格检查数值是否在 `[-2^(W-1), 2^(W-1)-1]` 内）。
  - 无符号带位宽字面量在 `UInt<_>` 上下文中采用 `UInt<W>`，其他上下文默认为 `Bits<W>`（同样严格检查 `< 2^W`，且与目标位宽不匹配时报 `E102`）。

#### 字符串字面量
- 仅用于 `import "path"` 路径，支持 `\\`、`\"`、`\n`、`\t` 转义，不允许跨行裸换行。

---

## 3. 文件结构与导入（`import`）

一个 `.shdl` 文件由**导入声明**（位于文件前部）和**顶层声明**（`const`、`enum`、`bundle`、`module`）组成。

```rust
// 1. 导入其他 SimHDL 源码文件（禁止加 as 别名）
import "./handshake.shdl";
import "./sub/acc_counter.shdl";

// 2. 编译期导入外部 JSON / TOML 数据表（必须加 as <别名>）
import "./fir_cfg.json" as cfg;
import "./chip_params.toml" as chip;
```

### 导入规则
- 路径相对于**当前 `.shdl` 文件所在目录**解析。
- 支持菱形导入（`A` 和 `B` 同时导入 `common.shdl`，只加载一次）；禁止循环导入（`E012`）。
- 外部 `.json` / `.toml` 支持的数据类型为：**整数（含负数）、布尔值、数组、对象/表**；不支持浮点数、字符串、null、日期时间（`E010`）。
- 访问导入的编译期数据：
  - 对象字段：`cfg.channels`、`cfg.filter.order`
  - 数组元素：`cfg.coeffs[i]`（索引须为编译期整数，自动越界检查）
  - 数组长度：`cfg.coeffs.len()`

---

## 4. 数据类型系统

### 4.1 标量与专用端口类型

| 类型 | 写法 | 位宽 | 允许出现的场合 | 支持运算 |
|---|---|---|---|---|
| 布尔 | `Bool` | 1 | 端口、内部信号 | `&&`, `\|\|`, `!`, `==`, `!=`（`if` 条件必须为 `Bool`） |
| 位向量 | `Bits<W>` | `W >= 1` | 端口、内部信号 | `&`, `\|`, `^`, `~`, `<<`, `>>`, `==`, `!=`, 切片, 拼接（**禁止 `+ - * < >`**） |
| 无符号整数 | `UInt<W>` | `W >= 1` | 端口、内部信号 | `+`, `-`（返回 `W+1` 位）, `*`（返回 `W1+W2` 位）, `&`, `\|`, `^`, `~`, `<<`, `>>`, `< <= > >= == !=`, 切片, 拼接 |
| 有符号整数 | `SInt<W>` | `W >= 1` | 端口、内部信号 | 有符号 `+`, `-`（返回 `W+1` 位）, `*`, 一元 `-`, `&`, `\|`, `^`, `~`, `<<`, 算术右移 `>>`, `< <= > >= == !=` |
| 时钟 | `Clock` | 1 | 仅端口、`domain` | 禁止用于普通内部信号及数据运算 |
| 复位 | `Reset(async\|sync, high\|low)` | 1 | 仅端口、`domain` | 两个属性可任意顺序书写；禁止用于普通内部信号及数据运算 |

### 4.2 枚举（`enum`）

```rust
// 显式指定位宽和编码值
enum FsmState : UInt<2> {
    Idle = 0,
    Run  = 1,
    Done = 2,
}

// 省略位宽和编码值：自动从 0 递增并计算最小位宽
enum OpCode {
    Nop,       // 0
    Add,       // 1
    Sub = 4,   // 4
    Xor,       // 5  (自动位宽 3-bit)
}
```

- 引用枚举值统一写 `EnumName::Variant`（如 `FsmState::Idle`）。
- 枚举是强类型，不可与整数隐式混用（仅同枚举类型支持赋值、`==`/`!=`、`match`；如需转位向量可用 `.as_bits()` / `.as_uint()`）。
- 生成 Verilog 时统一输出 `localparam [W-1:0] FSM_STATE_IDLE = 2'd0;`，代码中全部以符号名引用。

### 4.3 结构体接口（`bundle`）

```rust
// 支持泛型参数与默认值，支持嵌套其他 bundle
bundle Handshake<W: usize = 8> {
    valid: out Bool,
    ready: in  Bool,
    data:  out UInt<W>,
}

bundle DualChannel<W: usize = 8> {
    tx: master Handshake<W>,
    rx: slave  Handshake<W>,
}
```

- 字段方向：普通字段用 `in`/`out`，嵌套 Bundle 字段用 `master`/`slave`。
- 作为**模块端口**使用时，必须用 `master`（保持原方向）或 `slave`（翻转全部字段方向，嵌套 `slave` 二次翻转自动还原）。
- 作为**模块内部信号**使用时（如 `bus: Handshake<8>;`），无需方向关键字，可通过 `bus.valid` 访问字段或用 `<>` 整包连接。

### 4.4 定长硬件数组（`Vec<T, N>`）

```rust
taps: Vec<SInt<18>, 4>;
mem:  Vec<UInt<16>, DEPTH> init(0);
```

- `N` 必须为编译期正整数（`>= 1`）。
- 内部 1D 标量数组在 Verilog-2001 中直接生成原生二维数组 `reg [15:0] mem [0:7];`，支持动态索引读写（`mem[raddr]`、`mem[waddr] = wdata;`）与逐元素复位展开。
- 作为模块端口的 `Vec` 或 `Vec<Bundle, N>` 在 Verilog-2001 中自动扁平化为 `<name>_0`, `<name>_1`, ...，动态索引读自动生成干净的多路选择。

---

## 5. 模块定义与参数化（`module`）

```rust
// 参数化握手累加计数器模块
module AccCounter<WIDTH: usize = 8, MAX_VAL: usize = 100>(
    clk:   in     Clock,             // 系统时钟
    rst_n: in     Reset(async, low), // 异步低有效复位
    en:    in     Bool,              // 累加使能信号
    din:   in     UInt<WIDTH>,       // 输入增量数据
    tx:    master Handshake<WIDTH>,  // 下游握手输出接口
) {
    // 模块体：domain / const / 信号声明 / inst / area / on / for / gen if / 语句
}
```

- **泛型参数与 Verilog `parameter` 生成**：
  - 语法：`<NAME: usize [= default_expr], ...>`；无参数时省略 `<...>`。
  - 当泛型参数均可用于标准 Verilog-2001 `parameter`（例如端口/信号位宽 `[WIDTH-1:0]`、比较阈值 `MAX_VAL`、同宽进位丢弃 `(acc + din).trunc(WIDTH)` 等）时，编译器**直接生成单个参数化 Verilog 模块**：
    ```verilog
    module AccCounter #(
        parameter WIDTH   = 8,
        parameter MAX_VAL = 100
    ) ( ... );
    ```
    所有不同参数的例化共享同一个 `.v` 文件并通过 `#(.WIDTH (16), .MAX_VAL (255))` 覆写参数；同时编译器仍会对每一组具体例化参数执行完整的位宽溢出与静态检查！
  - 仅当参数引起结构级编译期展开差异（如 `clog2(DEPTH)`、数组长度、`for` 循环展开次数、`gen if` 条件）时，才按需回退为具体参数特化。
- **端口方向合法性**：
  - `in` / `out`：仅用于标量、`Clock`、`Reset`、`Vec<标量, N>`。
  - `master` / `slave`：仅用于 `bundle` 或 `Vec<bundle, N>`。
  - 误用将报 `E601`。
- **顶层模块选择**：命令行未传 `--top` 时，默认以入口 `.shdl` 文件中**最后一个** `module` 作为顶层模块。

---

## 6. 时钟域划分（`domain` / `on`）

```rust
// 带复位的时钟域
domain sys(clk, rst_n);

// 无复位的时钟域（此域下禁止声明带 init(...) 的寄存器）
domain free_run(clk);
```

### 归属规则（零隐式歧义）

1. **单时钟域模块**：模块仅声明 1 个 `domain` 时，所有触发器声明与赋值自动归属该域，无需重复书写时钟与复位。
2. **多时钟域模块**：模块声明 **2 个及以上** `domain` 时，编译器**禁止隐式默认域**——所有触发器声明及对其的赋值必须显式写在 `on <domain_name> { ... }` 代码块内（否则报 `E602`）。
3. **跨时钟域检查（CDC）**：若 `dom_a` 寄存器的值（或经组合逻辑传播后的信号）直接进入 `dom_b` 寄存器的赋值或条件判断，编译期报 `E501`；设计同步器时使用显式 `cdc_sync(sig)` 放行。

```rust
domain src_dom(src_clk, src_rst_n);
domain dst_dom(dst_clk, dst_rst_n);

on src_dom {
    src_flag: Bool init(false);
    area src_toggle {
        if src_pulse {
            src_flag = !src_flag;
        }
    }
}

on dst_dom {
    // 显式标注同步器入口，通过 CDC 检查
    sync_ff1: Bool next(cdc_sync(src_flag)) init(false);
    sync_ff2: Bool next(sync_ff1) init(false);
    // 无复位边沿延迟寄存器（演示 asReg()）
    sync_dly: Bool asReg();
    area dst_edge {
        sync_dly = sync_ff2;
    }
}
```

---

## 7. 无关键字信号声明与类型推断

SimHDL **彻底移除了 `wire` 与 `reg` 关键字**，通过声明子句直观区分组合信号与触发器：

### 7.1 组合信号（自动判定为 `wire`）

1. **显式类型声明**（不含任何寄存器子句）：
   ```rust
   next_state: FsmState;                 // 先声明，后续在逻辑块/语句中驱动
   coeff:      SInt<DATA_W> = cfg.coeffs[i]; // 声明并直接赋值
   tap_ext:    Vec<SInt<18>, 4>;         // 组合数组
   ```
2. **隐式类型推断绑定**（仅类型推断，绝无隐式类型转换）：
   当 `name = expr;` 左侧的 `name` 在当前作用域中尚未声明，且右侧 `expr` 具有唯一确定的具体硬件类型时，编译器自动将 `name` 声明为该类型的组合信号：
   ```rust
   is_max  = (acc == MAX_VAL);    // 自动推断为 Bool
   prod    = din[i] * coeff;      // 自动推断为 SInt<16>
   sum_lo  = tap_ext[0] + tap_ext[1]; // 自动推断为 SInt<19>
   acc_sum = sum_lo + sum_hi;     // 自动推断为 SInt<20>
   ```
   - 若右侧本身无确定类型（例如裸整数字面量 `x = 0;`），仍需显式标注类型（`x: UInt<8> = 0;`），避免任何位宽猜测。
   - 若 `name` 已在当前作用域或外层模块中声明，则 `name = expr;` 表示对已有信号的普通驱动赋值。

- 任何组合信号必须有且仅有一处有效驱动源（否则报 `E301` 未驱动或 `E201` 多驱）。
- 同一 `area` 内允许先设默认值（`y: UInt<8> = 0;` 或 `y = 0;`）后再跟 `if en { y = 1; }`，自动合并进该 `area` 的 `always @(*)` 并保持声明顺序。

### 7.2 触发器（自动判定为 `reg`）

凡是带有 `init(...)`、`next(...)`、`next_when(...)` 或 `asReg()` 任一子句的信号声明，自动识别为时钟域触发器（`reg`）：

```rust
pipe_raw: UInt<8> asReg();                        // 1. 无复位触发器（asReg 显式标记）
acc:      UInt<8> init(0);                        // 2. 带复位值触发器
d1:       UInt<8> next(din);                      // 3. 无复位打一拍（RegNext）
d2:       UInt<8> next(d1) init(0);               // 4. 带复位打一拍
latched:  UInt<8> next_when(en, din) init(0);     // 5. 带使能打一拍（RegNextWhen）
d3:       UInt<8> init(0) next(din);              // init / next / next_when / asReg 顺序任意
```

- `init(...)` 的表达式必须是编译期常量（整数、布尔、枚举项、带位宽字面量、常量拼接/复制），且在无复位时钟域中使用会报 `E603`。
- 使用了 `next(...)` 或 `next_when(...)` 的寄存器会自动生成一个紧凑独立的 `always` 块，后续不可再对其赋值（否则报 `E201` 多驱）。
- 不可在一条声明中同时混写组合绑定 `= expr` 与寄存器子句（报 `E002`）。

---

## 8. 逻辑分组（`area`）与硬件语句

### 8.1 `area` 的语义、命名与外部访问

```rust
// 具名 area：
// 1. 内部局部信号在 Verilog 中自动加前缀 acc_ctrl_（如 acc_ctrl_is_max）
// 2. 逻辑归入该 area 专属的独立 Verilog 区块与 always 块
// 3. 外部可通过 acc_ctrl.<sig> 读取该 area 内部定义的信号
area acc_ctrl {
    is_max = (acc == MAX_VAL);
    if en {
        if is_max {
            acc = 0;
        } else {
            acc = (acc + din).trunc(WIDTH);
        }
    }
}

// 外部访问具名 area 内变量（生成 assign tx_valid = acc_ctrl_is_max;）
tx.valid = acc_ctrl.is_max;

// 匿名 area：仅做逻辑分组与独立 always 切分，不加前缀
area {
    valid_q.setWhen(en);
    valid_q.clearWhen(tx.ready);
}
```

- 不允许在 `area` 内部再嵌套 `area`（报 `E100`）。
- 外部访问 `area_name.sig` 若引用不存在的字段名，编译期报 `E101`。
- 单个 `area` 内可同时写局部组合信号逻辑和触发器逻辑，后端会在同一个 `area` 标题下**自动分离**组合部分（`assign`/`always @(*)`）和时序部分（`always @(posedge ...)`），绝不混在同一个 `always` 中。
- 若同一 `area` 内混用了“带 `init` 的触发器”与“无 `init` 的触发器”，编译器会发出 `W601` 警告并自动拆分为两个独立的 `always` 块，避免综合出多余复位 MUX。

### 8.2 连续顶层控制流覆盖规则（2B 语义）与多驱判定

在模块顶层（`area` 之外）书写相邻的硬件控制流语句（`if` / `match` / `.setWhen` / `.clearWhen`）驱动同一信号时，编译器将其归并入**同一个 `always` 块**，遵循硬件顺序赋值语义（**后面的条件覆盖前面的条件**），**不报 `E201`**：

```rust
// 相邻顶层 if 驱动同一寄存器：自动合并为单个 always 块（底覆顶，零 E201）
if en {
    valid_q = true;
}
if tx.ready {
    valid_q = false;
}
```

以下场景**仍然严格报 `E201`（多驱冲突，双位置高亮）**：
- 跨不同 `area` 驱动同一信号；
- 同一寄存器既使用 `next(...)`/`next_when(...)` 又在过程块中被赋值；
- 顶层两条普通直连赋值 `y = a; y = b;` 驱动同一线网；
- 两个子模块输出端口（或子模块输出与赋值语句）驱动同一信号。

### 8.3 支持的硬件语句

1. **直接赋值**：`lhs = rhs;`
   - `lhs` 可为信号、Bundle 字段（`tx.data`）、子模块输入端口（`u_sub.din`）、数组元素（`mem[waddr]`）或单比特索引。
   - 禁止向模块 `in` 端口赋值（`E601`）。
2. **置位 / 清零快捷方法**：`sig.setWhen(cond);` / `sig.clearWhen(cond);`
   - `setWhen(cond)`：支持 `Bool`（置 `true`）、`Bits<W>` / `UInt<W>`（置全 `1`）。
   - `clearWhen(cond)`：支持 `Bool`（清 `false`）、`Bits<W>` / `UInt<W>` / `SInt<W>`（清 `0`）。
   - 支持链式调用：`valid_q.setWhen(en).clearWhen(tx.ready);`（按从左到右顺序执行，条件同时为真时后者覆盖前者）。
   - `cond` 必须为 `Bool`。
3. **Bundle 整包连接**：`lhs <> rhs;`
   - 递归匹配两端 Bundle 结构，按字段 `in`/`out` 极性自动生成双向连线；结构或 `Reset` 属性不匹配报 `E107`。
4. **条件分支**：`if cond { ... } else if cond2 { ... } else { ... }`
   - `cond` 必须为 `Bool`。
   - 对组合信号赋值时，若无前置默认值且缺少 `else` 分支，编译期报 `E302`（潜在 Latch）。
5. **模式匹配**：
   ```rust
   match state {
       FsmState::Idle => {
           busy = false;
           done = false;
       }
       FsmState::Run => {
           busy = true;
       }
       FsmState::Done => {
           done = true;
       }
       _ => {
           busy = false;
       }
   }
   ```
   - 分支间的逗号 `,` 可省略。
   - 组合逻辑中对组合信号赋值时，要求无前置默认值的情况下 `match` 必须穷尽（包含 `_` 通配符，或完整覆盖所有 `enum` 项 / `Bool` 真假 / `<= 8`-bit 全部值），否则报 `E302`（潜在 Latch）。

---

## 9. 子模块例化（`inst`）

```rust
// 方式 1：内联绑定端口（标量用 =，Bundle 用 <>）
inst u_acc_narrow = AccCounter<8, 100>(
    clk   = clk,
    rst_n = rst_n,
    en    = en_narrow,
    din   = din_narrow,
    tx    <> tx_narrow,
);

// 方式 2：例化体内保留注释，例化后再通过 u_acc_wide.<port> 单独绑定
inst u_acc_wide = AccCounter<16, 255>(
    clk   = clk,
    rst_n = rst_n,
    // en  = en_wide,
    // din = din_wide,
    // tx  <> tx_wide,
);
tx_wide <> u_acc_wide.tx;
u_acc_wide.din = din_wide;
u_acc_wide.en  = din_wide[0];
```

- **零多余中间 `assign`**：无论是内联绑定还是例化后的 `u_acc_wide.din = din_wide;`、`u_acc_wide.en = din_wide[0];`、`tx_wide <> u_acc_wide.tx;`，只要端口未被外部多处读取，编译器全部直接内联到 Verilog 端口连接列表（生成 `.en (din_wide[0])`、`.din (din_wide)`、`.tx_valid (tx_wide_valid)`），**不生成任何冗余中间 `wire` 或 `assign`**。
- **例化内注释直通**：写在 `inst (...)` 括号内的单行注释（包括被注释掉的绑定行）完整透传到生成的 Verilog 例化体内。
- 子模块的所有输入方向端口必须被驱动且仅驱动一次（未连报 `E301`，重复绑定报 `E201`）。

---

## 10. 编译期元编程（`const` / `for` / `gen if`）

### 10.1 编译期常量 `const`

```rust
const NUM_TAPS: usize = cfg.coeffs.len();
const ADDR_W:   usize = clog2(DEPTH);
const USE_PIPE: Bool  = cfg.enable_pipe;
```

- 支持文件顶层与模块/块内声明，类型标注支持 `: usize`、`: Bool` 或省略。
- 编译期内置函数：
  - `clog2(n)`：向上取整 $\lceil \log_2 n \rceil$（`clog2(1)=0`, `clog2(2)=1`, `clog2(3)=2`, `clog2(4)=2`, `clog2(8)=3`, `clog2(9)=4`；负数报 `E014`）。
  - `max(a, b)`、`min(a, b)`：返回两整数的最大/最小值。

### 10.2 编译期循环展开 `for`

```rust
// 左闭右开：i = 0, 1, 2, 3
for i in 0..NUM_TAPS {
    // 模块级包裹具名 area：自动展开为 tap_0, tap_1, tap_2, tap_3 并附注释 // [i = 0]
    area tap {
        coeff: SInt<8> = cfg.coeffs[i];
        prod = din[i] * coeff;
        tap_ext[i] = prod.resize(18);
    }
}

// 左闭右闭：i = 0, 1, 2, 3
for i in 0..=3 { ... }
```

- `for` 既可用于模块顶层（展开信号、子模块例化、`area`），也可用于 `area`/`if`/`match` 内部（在同一 `always` 块内展开语句）。
- 循环体内部声明的信号/`inst`/具名 `area` 会自动附带循环变量下标后缀（如 `tap_0_coeff`、`w_0`、`u_ch_0`），保证展开后名称唯一、可读且零冲突。

### 10.3 编译期条件生成 `gen if`

```rust
gen if cfg.enable_pipe {
    pipe_sum: SInt<ACC_W> next(acc_sum) init(0);
    dout = pipe_sum.round(PROD_W);
} else gen if cfg.bypass {
    dout = din[0].resize(PROD_W);
} else {
    dout = acc_sum.sat(PROD_W);
}
```

- `gen if` 的条件必须为编译期 `Bool` 常量；未命中的分支不会生成任何硬件与 Verilog 代码。
- 与硬件运行时条件选择 `if` 语法完全分离，零语义混淆。

---

## 11. 表达式、运算符优先级与内置方法

### 11.1 运算符优先级表（从高到低）

| 优先级 | 运算符 / 语法 | 结合性 | 说明 |
|---:|---|---|---|
| 1（最高） | 字面量、`true`/`false`、`Enum::Var`、`func(...)`、`(e)`、`{a, b}`、`{N{a}}` | — | 初级表达式、拼接、复制 |
| 2 | `e.field`、`e.method(...)`、`e[i]`、`e[hi:lo]` | 左结合 | 后缀访问（含 `area.sig`）、方法、索引、切片 |
| 3 | `!e`、`~e`、`-e` | 右结合 | 逻辑非（`Bool`）、按位取反、算术取负（`SInt`） |
| 4 | `*` | 左结合 | 乘法（结果位宽 `W1 + W2`） |
| 5 | `+`、`-` | 左结合 | 等宽加减法（**结果位宽 `W + 1`**，完整保留进/借位） |
| 6 | `<<`、`>>` | 左结合 | 移位（`SInt` 的 `>>` 为算术右移 `>>>`） |
| 7 | `<`、`<=`、`>`、`>=` | 左结合 | 大小比较（`UInt`/`SInt` → `Bool`） |
| 8 | `==`、`!=` | 左结合 | 相等比较（任意同标量类型 → `Bool`） |
| 9 | `&` | 左结合 | 按位与 |
| 10 | `^` | 左结合 | 按位异或 |
| 11 | `\|` | 左结合 | 按位或 |
| 12 | `&&` | 左结合 | 逻辑与（`Bool`） |
| 13 | `\|\|` | 左结合 | 逻辑或（`Bool`） |
| 14（最低） | `cond ? then_expr : else_expr` | 右结合 | 三目条件表达式 |

### 11.2 运算位宽规则

| 运算 | 操作数要求 | 结果类型与位宽 |
|---|---|---|
| `a + b` / `a - b` | 同为 `UInt<W>` 或同为 `SInt<W>`（等宽） | **`UInt<W + 1>` / `SInt<W + 1>`**（保留进/借位；若需同宽回绕请显式写 `(a + b).trunc(W)`） |
| `a * b` | 同为 `UInt`（`W1`, `W2`）或同为 `SInt`（`W1`, `W2`） | `UInt<W1 + W2>` / `SInt<W1 + W2>` |
| `a << k` / `a >> k` | `a` 为 `Bits`/`UInt`/`SInt`；`k` 为常量 `0 <= k < W` 或硬件 `UInt<K>` | 与 `a` 相同（`W` 位） |
| `a & b` / `a \| b` / `a ^ b` | 同类型且等宽（`Bits`/`UInt`/`SInt`） | 与操作数相同 |
| `a[hi:lo]` | `a` 为 `Bits`/`UInt`/`SInt`；常量满足 `0 <= lo <= hi < W` | `Bits<hi - lo + 1>` |
| `a[idx]`（标量位选） | `a` 为 `Bits`/`UInt`/`SInt`；`idx` 为常量 `< W` 或硬件 `UInt` | `Bool` |
| `v[idx]`（数组索引） | `v` 为 `Vec<T, N>`；`idx` 为常量 `< N` 或硬件 `UInt` | `T` |
| `{a, b, ...}` | 各元素位宽明确（不可为空） | `Bits<Wa + Wb + ...>` |
| `{N{a}}` / `{N{a, b}}` | `N` 为编译期正整数（`>= 1`） | `Bits<N * W>` |

### 11.3 显式类型转换与四大位宽调整方法（1B 语义）

| 方法 | 适用接收者类型 | 约束 | 行为与返回类型 |
|---|---|---|---|
| `.as_bits()` | `Bool`, `Bits`, `UInt`, `SInt`, `enum` | — | 转为 `Bits<W>` |
| `.as_uint()` | `Bool`, `Bits`, `UInt`, `SInt`, `enum` | — | 转为 `UInt<W>`（`SInt` 自动加 `$unsigned`） |
| `.as_sint()` | `Bool`, `Bits`, `UInt`, `SInt` | — | 转为 `SInt<W>`（非 `SInt` 自动加 `$signed`） |
| `.as_bool()` | `Bool`, `Bits<1>`, `UInt<1>`, `SInt<1>` | 必须 `W == 1`（否则 `E106`） | 转为 `Bool` |
| `.resize(N)` | `Bits<W>`, `UInt<W>`, `SInt<W>` | 编译期常量 `N >= 1`（否则 `E106`） | **`N > W` 自动扩展**（`UInt`/`Bits` 补零、`SInt` 符号扩展）；**`N < W` 截去低位**（保留高位 `[W-1 : W-N]`）；`N == W` 不变 |
| `.trunc(N)` | `Bits<W>`, `UInt<W>`, `SInt<W>` | 编译期常量 `1 <= N <= W`（否则 `E106`） | **截去高位**（保留低 `N` 位 `[N-1 : 0]`，如 `(acc + din).trunc(WIDTH)`） |
| `.round(N)` | `UInt<W>`, `SInt<W>` | 编译期常量 `1 <= N <= W`（否则 `E106`） | **舍入截低位**（对被丢弃低 `W-N` 位的最高位执行 half-up 舍入，自动生成去重 Verilog `function round_{u|s}_{W}_{N}`） |
| `.sat(N)` | `UInt<W>`, `SInt<W>` | 编译期常量 `1 <= N <= W`（否则 `E106`） | **饱和截高位**（高位溢出时钳位至目标范围 `[0, 2^N-1]` 或 `[-2^(N-1), 2^(N-1)-1]`，自动生成去重 Verilog `function sat_{u|s}_{W}_{N}`） |

> 旧版 `.zext()` / `.sext()` / `.add_ext()` / `.sub_ext()` 已正式移除（调用将报 `E106`）：扩展统一使用 `.resize(N)`，全精度加减直接使用 `+` / `-`。

### 11.4 特殊硬件函数

- `cdc_sync(expr)`：标注跨时钟域同步入口，透传 `expr` 的类型与值，不生成额外逻辑，用于向 CDC 检查器声明工程师有意为之的跨时钟域边界（如 2-FF 同步器第一级或格雷码同步）。

---

## 12. Verilog-2001 生成映射速查

- **模块布局**：
  1. 确定性文件头（`// Generated by SimHDL v0.1 from ...`）
  2. `module Name #(parameter ...) (ports...);`（端口列对齐，同线行尾注释保持同行）
  3. 枚举 `localparam`
  4. **全部内部 `wire` / `reg` 声明统一置顶**（含 `area` 内部信号，按列对齐，位于任何逻辑之前）
  5. 按需生成的纯组合辅助函数（`bits_*` / `round_*` / `sat_*`）
  6. 按逻辑功能 `area` 划分的 `assign`、`always @(*)`、`always @(posedge ...)` 与子模块例化
  7. `endmodule`
- **命名规则**：
  - 模块/端口/顶层信号保持原名；支持 Verilog `parameter` 的参数化模块保留原模块名（仅单个 `.v` 文件），仅在无法参数化且同一构建存在多组特化时才附加后缀。
  - Bundle：`tx.valid` → `tx_valid`；嵌套 `axi.aw.addr` → `axi_aw_addr`。
  - 具名 `area foo` 内局部信号 `tmp` → `foo_tmp`。
  - 枚举 `FsmState::WaitAck` → `localparam [W-1:0] FSM_STATE_WAIT_ACK = ...;`。
  - 绝不生成 `_zz_123` 匿名临时信号。
- **4 种标准复位模板**：
  - `Reset(async, low)` → `always @(posedge clk or negedge rst_n)` + `if (!rst_n)`
  - `Reset(async, high)` → `always @(posedge clk or posedge rst)` + `if (rst)`
  - `Reset(sync, low)` → `always @(posedge clk)` + `if (!rst_n)`
  - `Reset(sync, high)` → `always @(posedge clk)` + `if (rst)`
  - 无复位触发器（`asReg()` 或仅 `next(...)`）→ `always @(posedge clk)`（无复位分支）
- **文件组织**：默认一模块一文件（`<ModuleName>.v`），加 `--filelist` 生成按依赖排序（子模块在前、顶层在后）的 `filelist.f`，加 `--single-file` 合并为单个 `<TopName>.v`。

---

## 13. 诊断错误码与警告码速查表

| 编号 | 级别 | 含义 |
|---|---|---|
| `E001` | Error | 词法错误（非法硬件字面量、非法字符、未闭合字符串/块注释） |
| `E002` | Error | 语法解析错误（缺少分号/括号、重复 `init`/`next`/`asReg()` 子句、混用 `= expr` 与寄存器子句等） |
| `E010` | Error | 导入格式/数据类型错误（非法扩展名、JSON/TOML 缺少 `as`、含不支持的浮点/字符串/null） |
| `E011` | Error | 顶层符号重名（跨文件或同文件重复定义 `module`/`bundle`/`enum`/`const` 或数据别名） |
| `E012` | Error | 文件循环 `import` |
| `E013` | Error | 文件不存在或读取失败 |
| `E014` | Error | 编译期常量求值错误（未定义常量、算术/移位溢出、数组越界、非编译期表达式） |
| `E100` | Error | 模块/Bundle 递归循环、超出最大特化深度、未知模块名、嵌套 `area` |
| `E101` | Error | 类型不匹配（跨类型混用、非 `Bool` 条件、`Bits` 做算术、`Clock`/`Reset` 用作信号、访问未知 `area.field` 等） |
| `E102` | Error | 位宽/长度不匹配（不等宽运算、`+`/`-` 的 `W+1` 位结果直接赋给 `W` 位目标未截位、零位宽、常量移位超宽、空拼接） |
| `E103` | Error | 字面量或枚举值溢出目标位宽 |
| `E104` | Error | 无位宽字面量缺少类型上下文（如 `{0, a}`） |
| `E105` | Error | 切片 `[hi:lo]` 或常量索引 `[idx]` 越界 |
| `E106` | Error | 显式方法非法或参数越界（如调用已移除的 `.zext`/`.sext`/`.add_ext`/`.sub_ext`，`.trunc`/`.round`/`.sat` 放大位宽，非 1-bit 调用 `.as_bool()`） |
| `E107` | Error | Bundle `<>` 连接结构、字段类型或 `Reset` 属性不匹配 |
| `E108` | Error | 枚举定义为空、变体名重复或引用未知枚举项 |
| `E201` | Error | **多驱冲突（Multi-Driver）**，同时标注两处冲突驱动源（跨 `area`、子模块输出冲突、`next` 与赋值冲突等） |
| `E301` | Error | **未驱动信号**（输出端口、内部组合信号、部分未驱动 `Vec` 或子模块输入端口未连接） |
| `E302` | Error | **潜在 Latch**（组合逻辑 `if` 缺 `else` 且无默认值，或 `match` 未穷尽） |
| `E401` | Error | **组合环（Combinational Loop）**，支持模块内及跨子模块检测并打印完整环路链 |
| `E501` | Error | **跨时钟域违例（CDC）**，提示使用 `cdc_sync(...)` |
| `E601` | Error | 端口方向误用（写 `in` 端口、`master`/`slave` 与 `in`/`out` 混用、子模块输出直连触发器） |
| `E602` | Error | 多时钟域模块中触发器未包裹在 `on <domain>` 内，或引用未知时钟域 |
| `E603` | Error | 无复位时钟域中声明带 `init(...)` 的触发器 |
| `E604` | Error | 单个 `area` 内驱动了分属不同时钟域的触发器 |
| `E605` | Error | 标识符命中 IEEE 1364-2001 Verilog 保留字 |
| `E606` | Error | 展开后的 Verilog 标识符冲突（如 `tx_valid` 与 `tx.valid` 重名，或与枚举 `localparam` 重名） |
| `W601` | Warning | 同一 `area` 同时驱动有复位与无复位触发器（已自动拆分为两个独立 `always` 块） |

---

## 14. CLI 使用手册

```bash
# 1. 仅检查语法、展开与六大静态检查（不写文件，适合开发期与 CI）
simhdl check <entry.shdl> [--top <ModuleName>]

# 2. 编译检查并生成可读 Verilog-2001
simhdl build <entry.shdl> [-o <out_dir>] [--top <ModuleName>] [--single-file] [--filelist]
```

- `-o, --out <out_dir>`：输出目录，默认为 `build`。
- `--top <ModuleName>`：显式指定顶层模块名（默认取入口文件最后一个 `module`）。
- `--single-file`：将全部模块按依赖序合并输出为单个 `<TopName>.v`。
- `--filelist`：生成按依赖序排列的 `<out_dir>/filelist.f`，可直接喂给 VCS / Verilator / Vivado / DC。
- **退出码**：无 Error 时返回 `0`（仅有 Warning 仍正常产出 `.v` 并在 stderr 打印警告）；存在任意 Error 时返回非 `0` 且绝不写出残缺 `.v` 文件。

---

## 15. 完整 EBNF 语法速览

```ebnf
file          ::= import_decl* top_item* ;
import_decl   ::= "import" STRING ( "as" IDENT )? ";" ;
top_item      ::= const_decl | enum_decl | bundle_decl | module_decl ;

const_decl    ::= "const" IDENT ( ":" ( "usize" | "Bool" ) )? "=" expr ";" ;

enum_decl     ::= "enum" IDENT ( ":" "UInt" "<" expr ">" )?
                  "{" ( enum_variant ( "," enum_variant )* ","? )? "}" ;
enum_variant  ::= IDENT ( "=" expr )? ;

param_list    ::= "<" ( param_decl ( "," param_decl )* ","? )? ">" ;
param_decl    ::= IDENT ":" "usize" ( "=" expr )? ;

bundle_decl   ::= "bundle" IDENT param_list?
                  "{" ( bundle_field ( "," bundle_field )* ","? )? "}" ;
bundle_field  ::= IDENT ":" port_dir type_expr ;

module_decl   ::= "module" IDENT param_list?
                  "(" ( port_decl ( "," port_decl )* ","? )? ")"
                  "{" module_item* "}" ;
port_decl     ::= IDENT ":" port_dir type_expr ;
port_dir      ::= "in" | "out" | "master" | "slave" ;

type_expr     ::= "Bool"
                | "Clock"
                | "Reset" "(" reset_spec "," reset_spec ")"
                | ( "Bits" | "UInt" | "SInt" ) "<" expr ">"
                | "Vec" "<" type_expr "," expr ">"
                | IDENT ( "<" ( expr ( "," expr )* ","? )? ">" )? ;
reset_spec    ::= "async" | "sync" | "high" | "low" ;

module_item   ::= domain_decl | on_domain | const_decl | signal_decl
                | inst_decl | area_block | for_item | gen_if_item | stmt ;

domain_decl   ::= "domain" IDENT "(" IDENT ( "," IDENT )? ")" ";" ;
on_domain     ::= "on" IDENT "{" module_item* "}" ;

signal_decl   ::= IDENT ":" type_expr ( "=" expr | reg_clause+ )? ";" ;
reg_clause    ::= "init" "(" expr ")"
                | "next" "(" expr ")"
                | "next_when" "(" expr "," expr ")"
                | "asReg" "(" ")" ;

inst_decl     ::= "inst" IDENT "=" IDENT ( "<" ( expr ( "," expr )* ","? )? ">" )?
                  "(" ( port_binding ( "," port_binding )* ","? )? ")" ";" ;
port_binding  ::= IDENT ( "=" | "<>" ) expr ;

area_block    ::= "area" IDENT? "{" module_item* "}" ;
for_item      ::= "for" IDENT "in" expr ( ".." | "..=" ) expr "{" module_item* "}" ;
gen_if_item   ::= "gen" "if" expr "{" module_item* "}"
                  ( "else" ( gen_if_item | "{" module_item* "}" ) )? ;

stmt          ::= assign_stmt | connect_stmt | action_stmt | if_stmt
                | match_stmt | for_stmt | gen_if_stmt ;
assign_stmt   ::= expr "=" expr ";" ;
connect_stmt  ::= expr "<>" expr ";" ;
action_stmt   ::= expr ( "." ( "setWhen" | "clearWhen" ) "(" expr ")" )+ ";" ;
if_stmt       ::= "if" expr "{" stmt* "}" ( "else" ( if_stmt | "{" stmt* "}" ) )? ;
match_stmt    ::= "match" expr "{" match_arm* "}" ;
match_arm     ::= ( "_" | expr ) "=>" "{" stmt* "}" ","? ;
for_stmt      ::= "for" IDENT "in" expr ( ".." | "..=" ) expr "{" stmt* "}" ;
gen_if_stmt   ::= "gen" "if" expr "{" stmt* "}"
                  ( "else" ( gen_if_stmt | "{" stmt* "}" ) )? ;
```
