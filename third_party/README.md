# 第三方代码说明

本目录仅维护一份带补丁的第三方依赖：修改版 Slint 软件渲染器。

## `i-slint-renderer-software` 1.18.1

- **作用**：Slint 的软件渲染器，主程序锁定 `slint =1.18.1`，此处版本与之严格一致。
- **来源**：取自 crates.io 发布的 `i-slint-renderer-software` 1.18.1 源码包，原样保留完整 `LICENSES/` 目录；相对上游 1.18.1 仅修改了 `lib.rs` 与 `draw_functions.rs` 两个文件（所有改动处均标有 `finyard:` 注释）。

### 补丁清单

1. **超大直角矩形裁剪（`lib.rs` `process_rectangle_impl`）**
   - **问题**：插件 `.slint` 界面中的直角矩形若宽或高超过 32767 物理像素（2x 缩放下约 16000 逻辑像素），上游 `cast()` 转 `i16` 会直接 panic 导致主程序退出。
   - **改动**：同步上游 Slint PR [#14252](https://github.com/slint-ui/slint/pull/14252)（提交 `e3c3ee3e5c0e5a1223f4d0fe360e2e252085236d`）的直角矩形裁剪逻辑，夹紧后与裁剪框求交，只绘制可见区域。

2. **超大 0° 线性渐变与中间和溢出防护（`lib.rs`、`draw_functions.rs`）**
   - **问题**：高度超过 32767 物理像素的竖向线性渐变在 `i16` 累加裁剪距离时会发生溢出（debug 构建 panic，release 构建回绕导致整块画错）。
   - **改动**：新增 `fit_gradient_clips` 按比例缩放裁剪段，并在 `lib.rs` 与 `draw_functions.rs` 的 `draw_linear_gradient` 开头将三段累加改为 `i32` 运算避免中间和溢出。
   - **已知限制**：带角度（非 0°）超大渐变的 32 位乘法未修改。

3. **长文本光标与选区矩形溢出修复（`lib.rs` `GlyphRenderer::fill_rectangle`）**
   - **问题**：在超长只读文本中放置光标后滚出 32767 物理像素，或全选超长不换行等宽代码行时，坐标转 `i16` 会 panic。
   - **改动**：同步上游 Slint PR #14747（提交 `d579ab856b82f8df2d19f8c21f13cfda8eb8d65c`），保留浮点坐标交给 `process_rectangle` 裁剪。

### 许可证说明

`i-slint-renderer-software` 采用三选一许可证（`GPL-3.0-only`、`LicenseRef-Slint-Royalty-free-2.0` 或 `LicenseRef-Slint-Software-3.0`），原文完整保留在 `third_party/i-slint-renderer-software/LICENSES/`。
finyard 按 **Slint Royalty-free 2.0** 使用：作为桌面应用的一部分修改与分发，在 `README.md` 提供 Slint 署名徽章，不单独分发该渲染器源码包。

### 升级 Slint 时移除补丁的步骤

当上游 Slint 正式版包含上述全部修复（含 PR #14252、#14747 及线性渐变重写）并升级 `slint` 版本后：
1. 删除 `third_party/i-slint-renderer-software/` 目录；
2. 删除根目录 `Cargo.toml` 中的 `[patch.crates-io]` 段（及不再需要的 `exclude = ["third_party"]`）；
3. 重跑 `cargo test --workspace` 及大尺寸矩形/渐变/长文本相关检查（含 debug 与 release 构建）。
