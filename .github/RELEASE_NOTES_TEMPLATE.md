# RabbitControl Windows Release 日志模板

发版时将下方正文填入附注 tag（`git tag -a vX.Y.Z -F <notes.txt>`），[ci.yml](workflows/ci.yml) 会直接读取附注 tag 正文生成 GitHub Release 说明。

> **格式约定**：正文不要使用 `#` 开头标题（`git tag -a -F` 默认将 `#` 开头行视为注释剥离；若确需保留须加 `--cleanup=verbatim`）。

```text
一句话概述本次版本的核心修复与功能改动：

1. **分类标题（如：修复…… / 新增……）**
   - 具体改动点（说明背景、模块与用户可感知效果）；
   - 具体改动点。
2. **分类标题（如：界面与交互优化）**
   - 具体改动点；
   - 具体改动点。

- `rabbitcontrol-win-vX.Y.Z-setup.exe`（Windows 安装程序，推荐）
- `rabbitcontrol-win-vX.Y.Z.zip`（绿色便携压缩包）
- `SHA256SUMS.txt`

- 直接运行新版 `setup.exe` 覆盖安装即可平滑升级，既有账号登录态与本机配置保持生效。
```
