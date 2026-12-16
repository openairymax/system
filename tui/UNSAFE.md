# unsafe 豁免登记

工作区把 `unsafe_code` 置为 `forbid`，本目录是它唯一的出口。放行要两条同时成立：

1. 文件登记在下表，且写清理由；
2. 每处 `unsafe` 上方有 `// SAFETY:` 说明。

`ci/checks/no_stub.py` 的 S004 两条都查：未登记按「需登记」判负，登记了但缺说明
按「缺注释」判负。只改其中一处不会被漏过，也不会把「为什么允许」丢进提交历史。

| 文件 | 理由 | 声明位置 |
|---|---|---|
| `crates/frame-alloc/src/main.rs` | 帧分配判据的计数分配器；四个方法原样转交 `System`，只加两个原子计数，不改变返回指针或布局语义 | 同目录 `Cargo.toml` 的 `[lints.rust] unsafe_code = "allow"` |
| `crates/vt-mode/src/lib.rs` | Linux VT 图形态切换；唯一一处 `ioctl(KDSETMODE)` 调用，只传描述符与整数模式，不涉及指针或内存布局 | 同目录 `Cargo.toml` 的 `[lints.rust] unsafe_code = "allow"` |

除本表之外没有其他豁免。新增一处必须同时改这里、所在 crate 的 `[lints.rust]`
与 `// SAFETY:` 注释；三处缺一即判负。
