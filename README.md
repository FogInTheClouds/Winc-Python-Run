# Winc Python Run

Winc 的 Python® 运行插件，适用于 Windows x64 和 Winc 0.3.601 及以上版本。运行脚本需要本机 Python 解释器。

解释器按项目保存，脚本在各自的 Run 标签里运行。Run 可以贴靠或浮动，收起面板后任务继续运行。控制台支持交互输入、查找和日志导出。

## 安装

1. 下载 `Winc-Python-Run-<版本>.zip`。[GitHub Releases](https://github.com/FogInTheClouds/Winc-Python-Run/releases/latest)
2. 在 Winc 中打开 **设置 → 插件 → 添加插件**，选中 ZIP，核对进程权限后启用。
3. 打开本地 `.py` 或 `.pyw` 文件，按 `Ctrl+Shift+F10` 运行，按 `状态栏 Run 图标` 显示或收起 Run。

解释器切换、快捷键和输出保留见[使用说明](plugins/python-run/README.md)。

## 构建

GitHub Actions 的 `Build Windows plugin` 工作流会将完整插件目录上传到 `Winc-Python-Run-<commit>`。发布时将 artifact 内的 `plugins/python-run/` 放入仓库的对应目录。Actions 会核对安装目录里 exe 的 SHA-256、生成它的工作流运行及源码提交。登记的 `commit` 填入包含 exe 的发布提交完整 SHA。

在 Windows x64 上使用 `x86_64-pc-windows-gnu` 工具链。将 MinGW-w64 的 `windres` 加入 `PATH`，并准备一个用于校验安装包的 `winc.exe`。

```powershell
cargo xtask package --winc "C:\Path\To\winc.exe"
```

`dist/` 下会生成安装 ZIP、源码 ZIP 和 `SHA256SUMS.txt`。依赖已缓存时，可以设置 `CARGO_NET_OFFLINE=true` 后离线打包。

## 许可

整体发行采用 GPL-3.0-or-later，原创插件代码同时按 MIT 授权。[GPL 许可证](LICENSE) · [MIT 许可证](plugins/python-run/LICENSE-MIT.txt)

主题配色来自 Winc v0.3.601，按 GPL-3.0-or-later 分发。备用字体 JetBrains Mono 按 SIL OFL 1.1 分发。[Winc 主题源码](https://github.com/DEEIX-AI/Winc/tree/v0.3.601/crates/winc-app/src/theme) · [字体许可证](plugins/python-run/LICENSE-JetBrainsMono.txt) · [第三方声明](plugins/python-run/THIRD-PARTY-NOTICES.txt)

本项目为非官方插件。Python 是 Python Software Foundation 的注册商标。
