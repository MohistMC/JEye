<h1 align="center">JEye</h1>

> 本工具由 AI 辅助开发。

JVM 实时性能分析桌面工具（Slint + Rust）。面向 Windows Server / VPS，也支持本机桌面；纯 CPU 软件渲染，无需显卡 / OpenGL。

## 功能

| 标签页 | 内容 |
|---|---|
| 实时监控 | 堆/老年代/Metaspace、YGC/FGC、JVM CPU、自身 CPU/内存、网络上下行（整机或选中 Java 进程，Windows ETW） |
| 类占用 | 当前堆对象按类统计，可切换排序 |
| 分配热点 | JFR 采样分配栈，时长可调 |
| 线程分析 | 线程列表 + CPU%、调用栈、死锁、Runnable 过滤，5 秒刷新 |
| CPU 时间线 | 每秒进程的 CPU 占用按线程堆叠，叠加堆曲线，点击任意秒查看当时线程明细 |
| GC 分析 | 堆状态、GC 次数/暂停/触发原因，原生 GC 线程给出等价诊断 |

其它：JDK 目录自动探测（JAVA_HOME → PATH → 各发行版安装目录）、JVM 参数查看/复制、堆转储、线程转储、CSV 导出、调用栈复制。

## 使用

运行 `jeye.exe`。首次启动在左上角确认 JDK `bin` 目录，再从下拉框选择目标 Java 进程。

- 进程级带宽采集需要**管理员权限**，否则自动回退到整机网卡。
- jcmd / jstat 需要与目标 JVM 同用户或管理员权限。
- 窗口标题每秒刷新，格式：`JEye · CPU x.x% · 内存 xx.x MB`（CPU/内存为本进程占用）。

导出文件默认落在 exe 同目录，不可写时回退 `%TEMP%`：

- `heap_<pid>_<时间>.hprof` —— 堆转储
- `thread_<pid>_<时间>.txt` —— 线程转储
- `array_<pid>_<时间>.hprof` —— 数组对象分析
- `alloc_<pid>.jfr` —— 分配采样临时文件
- `jvm_samples_<pid>_<时间>.csv` —— 监控采样

程序不生成 `.log` 文件；启动失败会弹窗说明原因。

## 构建

```bash
cargo build --release
```

产物：`target/release/jeye.exe`。默认 feature `software-render`（softbuffer，VPS/RDP 无显卡可用）。

其它 feature：

```bash
# 有显卡的桌面机器，画质更好
cargo build --release --no-default-features --features gpu-render

# 无窗口截图模式：设置 JEYE_SNAPSHOT=<输出目录> 后自动退出
cargo build --release --features snapshot
```

`.cargo/config.toml` 开启 MSVC CRT 静态链接，生成的 exe 不依赖 VC++ 运行库。Windows 下 `build.rs` 用 Windows SDK 的 `rc.exe` 把 `app.ico` 嵌入 exe；找不到 `rc.exe` 时只跳过内嵌图标，不影响编译。

依赖：`slint = 1.18.1`、`encoding_rs = 0.8`。运行时需要目标机的 JDK（用于 jcmd / jstat / JFR）。
