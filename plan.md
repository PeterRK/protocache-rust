# ProtoCache Rust 1.0.0 计划

更新于 2027-01-01，对照本地 C++ 提交 `73f0a39`。工作区版本为 `1.0.0`，变更日志仍标记为待发布，本地最近的发布标签为 `v0.1.1`。[版本配置](Cargo.toml) · [变更日志](CHANGELOG.md)

## 发布目标

1.x 面向 64 位平台上的可信输入，最低 Rust 版本为 1.89。公共 API 保持源码兼容，已有数据和 0.1.1 生成的绑定应继续可读、可用。extension 默认使用纯 Rust。直接解析 `.proto` 的 `native-proto` 依赖 Unix、C++17 和 protobuf 开发库。[兼容性契约](README.md#1x-compatibility-contract) · [构建说明](README.md#build-and-test)

## 已落地的优化与修复

- **整数 map 点查**。`MapView::find_scalar` 和 `ViewMap::find_scalar` 直接用内置整数键的小端字节定位，再核对候选位置的键。生成绑定也走这条路径。自定义 `MapKey` 可继续只实现 `as_key_bytes`。[读取实现](protocache-core/src/access.rs) · [兼容性回归](protocache-core/src/tests.rs)
- **压缩缓冲区复用**。`compress_into` 清空输出后按完整容量上界预留空间，修复了输入变大时可能预留不足的问题。回归测试覆盖复用同一缓冲区处理更大输入并解压还原。[实现与测试](protocache-core/src/utils.rs)

- **嵌套消息写回**。数组和 map 在解码时根据相邻载荷限定范围。新生成的 mutable 访问器直接读取目标字段，写回时按外置字段的实际结束位置确定子消息末尾，可读取旧写入器按不同字段顺序排列的载荷。仅在能确定完整范围时复制。遇到追加或废弃字段而无法定界时，按已知字段重建，未知字段可能被丢弃。4、16、64、128 项数组仅访问长度后写回，分别保持 164、596、2324、4628 字节。修复前 128 项增长到 264724 字节。已有绑定可继续使用，获得这项优化需要重新生成。[运行时](protocache-core/src/mutable.rs) · [跨 schema 回归](protoc-gen-pcrs/tests/fixtures/client.rs)
- **map 序列化**。索引构建成功后直接使用超图中已计算的三个槽位生成每个输入键的存储位置。此前针对这项改动单独做的九组合成序列化基准覆盖整数、短字符串、长字符串键和 6、32、1024 项，耗时中位数下降 2.9%–17.6%，完整样例下降约 5.4%。[索引构建](protocache-core/src/serialize.rs)
- **生成 API**。生成器和 Protobuf 写入端要求普通消息至少保留一个有效字段，密度按包括废弃字段在内的全部声明检查。有效消息在内容全为默认值时编码为一个零字。反射可以使用空或稀疏历史声明。mutable `HasField` 查询原输入的字段存在性，修改后的存在性由写回后的只读视图报告。生成器向 protoc 声明 proto3 optional 支持。包名、类型名和字段名遇到 Rust 关键字或生成 API 名称冲突时会消歧。枚举的同值别名生成关联常量。生成时拒绝只由数组和 map 别名形成的类型循环，允许经由普通消息递归。[生成器](protoc-gen-pcrs/src/main.rs) · [客户端测试](protoc-gen-pcrs/tests/fixtures/client.rs)

- **C++ 互通与输出**。低层消息编码按字段号连续排列外置子树。根数值和布尔数组可写入复用缓冲区。JSON 输出会报告最后一次缓冲写盘失败。benchmark 按所选项目加载输入，单项失败后继续执行并汇总错误。[编码](protocache-core/src/serialize.rs) · [输出](protocache-extension/src/utils.rs)

点查基准以 `1717f2a` 为对照，使用 Rust 1.93.1 优化构建和系统分配器。表大小为 8、256、8192 项，命中率为 0%、50%、100%。每组固定单核，交替运行两个版本，每轮 100 万次查询，取七轮耗时中位数。

| 合成负载 | 覆盖 | 耗时中位数降幅 |
|---|---|---:|
| 整数键点查 | i32、u32、i64、u64，共 36 组 | 19.6%–34.2% |
| 生成绑定按 ID 查对象并读取字段 | `Main → objects[id] → i32`，共 9 组 | 13.5%–21.7% |

36 组整数点查的分配计数均从每百万次查询 100 万次降至零。生成绑定在 256 项、50% 命中率下从 37.65 ms 降至 32.58 ms。两组测量都针对只读查询。

对照 `4c8cdaa` 的宽消息微基准中，一条消息包含 256 个带外置字符串的子消息。每轮加载同一条消息 300 次，每次访问全部 256 个子消息的可变访问器。两个版本使用相同的优化级别和运行时，固定单核，交替执行三组，每组取七轮中位数。三组中位数的中位数从 98.4 ms 降至 1.78 ms。测量范围仅含加载和访问。

## 验证状态

Rust 1.93.1 与 protoc 3.21.12 下，使用锁定依赖通过 workspace 的 109 项测试。另行通过默认纯 Rust extension 的 13 项测试、core release 的 50 项测试、重新生成测试绑定的 23 项测试，以及格式、Clippy、rustdoc 检查。另用本地 C++ 新版写出带未知根字段和子字段的 108 字节样本，经 Rust 旧 schema 修改并写回后，C++ 正确读回 48 字节结果中的已知字符串和数值。仓库中的旧绑定继续作为默认兼容性样本。生成客户端覆盖跨 schema 的子消息写回、旧载荷乱序、数组与 map、命名冲突、枚举别名和 optional 字段存在性。用 C++ 写入的缺席字段与显式零分别为 `[0]` 和 `[0x100, 0]`，与 Rust 回归样本一致。[CI 配置](.github/workflows/ci.yml)

## 发布前待办

1. 在最终提交上用 Rust 1.89 运行手动 CI，核对最低支持版本。填写变更日志的发布日期。[再生成脚本](scripts/regenerate-test-bindings.py)
2. 按依赖顺序对 `protocache-core`、`protocache-extension`、`protoc-gen-pcrs` 执行 registry dry-run 和上传。前一项进入索引后再继续，随后创建 `v1.0.0` 标签和 GitHub Release，核对 crates.io 和 docs.rs。
3. 后续性能工作优先使用真实 schema 和 dynamic/reflection 转换样本做 profile。此前动态数组和 map 原地编码的收益不稳定，已撤回。
