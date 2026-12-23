# FAE 发布操作手册

以下命令默认从仓库根目录运行。**FAE CLI、Python SDK 和 Rust 库各自维护版本，可独立发布。** `v*` Git 标签只触发 CLI 的 GitHub Release，不会上传 PyPI 或 crates.io，也不要求先发布 Rust 库（CLI 从同一提交构建本地路径依赖）。

| 发布对象 | 版本来源 | 渠道与入口 |
| --- | --- | --- |
| FAE CLI `fae` | [`app/fae/Cargo.toml`](../app/fae/Cargo.toml) 的 `[package].version` | GitHub Releases；推送对应的 `v<版本>` 标签触发 [Release workflow](../.github/workflows/release.yml) |
| Python SDK `fae-plugin-py`（导入名 `fae_plugin`） | [`python/fae-plugin-py/pyproject.toml`](../python/fae-plugin-py/pyproject.toml) 的 `[project].version` | PyPI / TestPyPI；手动运行 [`python/publish.sh`](../python/publish.sh) |
| Rust 基础库 | 各库 `Cargo.toml` 的 `[package].version` | crates.io；按第 3 节的依赖顺序发布 |
| Rust 图片库 `fae-image` | [`crates/fae-image/Cargo.toml`](../crates/fae-image/Cargo.toml) 的 `[package].version` | crates.io；按第 4 节独立发布 |

发布前从干净工作树开始，确认将要发布的提交、版本号、变更说明、目标仓库以及上传权限。更新 Cargo 清单时，保持 `Cargo.lock` 同步并审查其差异；发布 Rust crate 时，按第 3 或第 4 节进行本地验证。正式上传不要复用已发布版本，不要提交或在命令行中明写令牌。如果变更同时涉及 CLI 与 Python SDK，按实际支持的版本组合做插件联调，必要时在发布说明中标明兼容版本。

## 1. 发布 `app/fae`（GitHub Releases）

**本地 Agent 只需要升版、提交并推送代码，再打标签并推送标签。** 推送 `v<新版本号>` 后，GitHub Actions 自动构建、检查、打包并创建 GitHub Release；本地无需构建或上传产物。

1. 更新 `app/fae/Cargo.toml` 的 `[package].version`，同步 `Cargo.lock` 中 `fae` 的版本。未指定版本或升版策略时，默认只将补丁版本加 1（`+0.0.1`，例如 `1.2.3` → `1.2.4`）。
2. 提交本次发布的代码和版本变更，推送到目标发布分支。确认推送成功后，再给该提交打标签。
3. 用新版本号创建 `v<新版本号>` 标签，并只推送该标签。确认本地和远端都没有同名标签；不要覆盖已有标签。以下命令假定当前分支已跟踪正确的发布分支，标签推送到 `origin`；执行前将 `vX.Y.Z` 替换为实际标签。

   ```bash
   # 先审查并暂存本次发布的代码和版本文件
   tag=vX.Y.Z
   git commit -m "Release $tag"
   git push --no-follow-tags
   # 确认代码已推送，且 HEAD 就是发布提交后再执行：
   git tag -a "$tag" -m "Release $tag" HEAD
   git push origin "refs/tags/$tag"
   ```

推送标签即完成本地发布步骤。可在 GitHub Actions 的 **Release** 工作流查看结果。标签必须和 `app/fae` 的版本一致；如 `vX.Y.Z-rc.1` 会发布为预发布版。工作流成功后，GitHub Releases 会提供 5 个平台的 ZIP 和对应的 5 个 `.zip.sha256` 文件。验证预发布版时，从对应标签下载资产；安装脚本默认从 `releases/latest/download` 下载，本地验证可通过 `FAE_INSTALL_PACKAGE_DIR` 指定包含 ZIP 和校验文件的目录。

**只需本地构建时**，可用 [`scripts/build-fae-ctl.sh`](../scripts/build-fae-ctl.sh)。它生成裸二进制和对应的 `.sha256`，不会创建 Release。默认输出到 `docs/bin`，其中已有受 Git 跟踪的文件；建议用 `OUT_DIR` 指向临时目录：

```bash
OUT_DIR="$(mktemp -d)" bash scripts/build-fae-ctl.sh
```

该脚本在 Linux 默认构建 x86_64，在 macOS 默认构建 Apple Silicon 和 Linux x86_64（从 macOS 构建 Linux 需要 `cargo-zigbuild` 和 `zig`）。GitHub Release ZIP 由 [`scripts/package-release.py`](../scripts/package-release.py) 生成，不要把本地脚本生成的裸二进制当作 Release ZIP 上传。

## 2. 发布 Python `fae-plugin-py`（PyPI）

1. 更新 `python/fae-plugin-py/pyproject.toml` 的版本，检查 SDK README、许可证和对 CLI 的兼容说明。脚本要求 Bash 和 Python ≥ 3.10，并会在临时虚拟环境中安装 `build`、`twine`。
2. 先运行 SDK 测试并仅构建校验，不需要上传令牌：

   ```bash
   PYTHONPATH=python/fae-plugin-py/src python3 -m unittest discover -s python/fae-plugin-py/tests
   bash python/publish.sh --build-only
   ```

   脚本从源码副本生成一个 wheel 和一个源码包，执行 `twine check --strict`，默认将产物复制到 `python/fae-plugin-py/dist/`（可用 `DIST_DIR` 改位置）。建议在全新虚拟环境里安装**本次版本**的 wheel 并验证 `import fae_plugin`。正式发布命令会重新构建，只上传本次生成的文件，不会把 `dist/` 旧文件一起上传；验证与正式发布应使用同一提交。
3. 可选：先发 TestPyPI。确保当前环境的凭据属于 TestPyPI（如果 `TWINE_PASSWORD` 和 `PYPI_API_TOKEN` 同时存在，前者优先）：

   ```bash
   TWINE_REPOSITORY_URL=https://test.pypi.org/legacy/ bash python/publish.sh
   ```

4. 正式发 PyPI。切换为有项目上传权限的 **PyPI** 令牌，避免沿用 TestPyPI 的凭据或上传地址。交互终端未设置令牌时，脚本会隐藏输入；非交互环境必须通过密钥管理注入 `PYPI_API_TOKEN` 或 `TWINE_PASSWORD`。用户名默认是 `__token__`。

   ```bash
   TWINE_REPOSITORY_URL=https://upload.pypi.org/legacy/ bash python/publish.sh
   ```

5. 在 [PyPI 项目页](https://pypi.org/project/fae-plugin-py/) 检查目标版本及两个产物。在全新虚拟环境从正式 PyPI 安装并冒烟验证（将 `X.Y.Z` 替换为已发布版本）：

   ```bash
   python -m pip install --index-url https://pypi.org/simple 'fae-plugin-py==X.Y.Z'
   python -c 'import fae_plugin; from importlib.metadata import version; print(version("fae-plugin-py"))'
   ```

## 3. 发布 Rust crate（crates.io）

`app/fae` 和 `examples` 均声明了 `publish = false`，不走 crates.io。下列库按 **Cargo 包名**发布（不是目录名或 Rust 导入名）：

| 发布顺序 | Cargo 包名 | 清单 | 仓库内依赖 |
| --- | --- | --- | --- |
| 1 | `fae-async-openai-macros` | [`crates/async-openai-macros/Cargo.toml`](../crates/async-openai-macros/Cargo.toml) | 无 |
| 2 | `fae-async-openai` | [`crates/async-openai/Cargo.toml`](../crates/async-openai/Cargo.toml) | `fae-async-openai-macros`（`full` 会启用） |
| 3 | `fae-agent` | [`crates/fae-agent/Cargo.toml`](../crates/fae-agent/Cargo.toml) | `fae-async-openai`（`full`） |
| 4 | `fae-engine` | [`crates/fae-engine/Cargo.toml`](../crates/fae-engine/Cargo.toml) | `fae-agent`、`fae-async-openai`（`full`） |

1. **先将上述四个包各自的补丁版本加 1（`+0.0.1`）**。同步更新仓库内指向这四个包、同时声明 `path` 和 `version` 的依赖版本约束，以及 `Cargo.lock`。不改变 CLI 或 Python SDK 自身的版本。
2. **检查通过后再提交**。从仓库根目录运行以下检查；任何命令报错都先修复并重新验证，不提交发布变更，也不上传。检查差异后，只暂存本次发布涉及的文件并提交。

   ```bash
   cargo check --workspace --all-targets --locked
   cargo test --locked -p fae-async-openai-macros -p fae-async-openai -p fae-agent -p fae-engine
   ```

3. **提交后，按依赖顺序逐个上传**。确认目标版本尚未发布且账号有上传权限；需要时运行 `cargo login --registry crates-io`。每次 `cargo publish`（包括 `--dry-run`）都必须显式指定 **`--registry crates-io`**，不要依赖默认 registry 或改用镜像。每个包先将下方对应命令加上 `--dry-run` 验证，通过后再执行正式命令。发布 `fae-async-openai` 时可在 dry run 中加 `--features full`，覆盖下游使用的特性。

   ```bash
   cargo publish --registry crates-io -p fae-async-openai-macros
   cargo publish --registry crates-io -p fae-async-openai
   cargo publish --registry crates-io -p fae-agent
   cargo publish --registry crates-io -p fae-engine
   ```

   **不要并行发布。** 每发布一个包，先确认新版本已进入 crates.io 索引、能被下游 dry run 解析，再继续发布下一个包。索引尚未同步时，等待后重试下游 dry run，不要重复上传上游。任一步失败时，先处理失败原因，不要继续上传后续包。

## 4. 发布 Rust 图片库（crates.io）

`fae-image` 不依赖第 3 节的仓库内 Rust 库，可以独立发布。本节不调整 CLI 自身的版本，也不打 `v*` 标签。

1. **先升 `fae-image` 自身版本** 修改 [`crates/fae-image/Cargo.toml`](../crates/fae-image/Cargo.toml) 的 `[package].version`。未指定升版策略时，补丁版本加 1。

2. **同步锁文件并重新生成 API 文档。** 先运行 `cargo check -p fae-image` 更新 `Cargo.lock`，再运行生成脚本。脚本使用锁定依赖的 Rustdoc 更新 crate 内的 [`API.md`](../crates/fae-image/API.md)，该文件随本次 crate 一起发布。

   ```bash
   cargo check -p fae-image
   python3 scripts/generate-fae-image-api.py
   cargo check -p fae --locked
   cargo test -p fae-image --locked
   ```

3. **检查通过后提交 Git。** 审查并暂存本次发布的源码、两个 `Cargo.toml`、`Cargo.lock` 和生成的 `API.md`。确认暂存内容后提交：

   ```bash
   git diff --cached --check
   git commit -m "Release fae-image X.Y.Z"
   ```

4. **从该提交发布到 crates.io。** 确认新版本尚未发布且账号具备上传权限。先运行 dry run，成功后再正式上传；上传后在 [crates.io 的 `fae-image` 页面](https://crates.io/crates/fae-image)确认新版本。

   ```bash
   cargo publish --registry crates-io -p fae-image --locked --dry-run
   cargo publish --registry crates-io -p fae-image --locked
   ```

## 发布失败怎么处理

- **GitHub Actions 失败、Release 还未创建：** 临时 Runner 或网络问题可重跑原工作流；如果要修改代码或版本对应关系，不要强推已公开标签，应修复后用新版本、新标签。若 Release 已创建，先检查资产，避免盲目重跑 `gh release create`。
- **PyPI 上传失败：** 先检查是否是令牌、上传地址错误，或 wheel / 源码包只上传成功了一部分。不要覆盖已有文件或假定删掉就能用同名文件重传；发现产物有问题时升版重发。
- **crates.io 上传后发现缺陷：** 不能覆盖已发布版本。发布修复版；必要时经确认后 yank 问题版本（已有 lockfile 仍可能使用该版本）。
