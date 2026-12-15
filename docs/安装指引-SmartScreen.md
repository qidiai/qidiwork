# QIDI 办公工作台 · Windows 安装指引

> 适用版本：v0.1.13 及以上（以下载页显示的当前版本为准） · 下载：<https://qidiwork.qidiai.ltd/>

## 系统要求

- **Windows 10 及以上（64 位）**。
- **Windows 7 / 8 / 8.1 不支持**：界面依赖 WebView2（仅支持 Win10+），程序编译工具链同样仅支持 Win10+。在 Win7 上安装后会出现 `0xc0000005` 或「无法定位程序输入点 GetSystemTimePreciseAsFileTime」等报错——这是系统版本过旧，**不是安装包损坏或病毒**，请换用 Win10 及以上电脑。

## 安装步骤

1. **下载安装包**：在下载中心点击「下载」，得到下载页显示的当前版本（文件名形如 `qidiwork-setup-<版本>.exe`，约 37–40 MB）。
2. **（可选）校验文件**：在 PowerShell 中执行
   ```powershell
   Get-FileHash .\qidiwork-setup-<版本>.exe -Algorithm SHA256
   (Invoke-RestMethod https://qidiwork.qidiai.ltd/releases/latest.json).gui.sha256
   ```
   两条命令输出的值应一致（不区分大小写）。这样校验值始终跟随下载页当前版本，不再写死在文档里。
3. **运行安装程序**：双击安装包。
4. **首次启动**：安装勾选"运行"时程序会自动打开；也可从桌面/开始菜单启动「QIDI 办公工作台」。
5. **登录 / 配置模型**：首次启动会引导登录 QIDI 账号并选择模型；也可跳过登录，在设置面板填入模型 API Key（支持多家模型服务商），保存后即可对话。

## 遇到 SmartScreen 蓝色提示怎么办

**版本说明**：当前所有版本均无 Authenticode 代码签名
（SignPath Foundation 申请未通过，新方案选定中，见 `docs/ops/code-signing.md`），
Windows 11/10 首次运行时可能弹出蓝色窗口
「Windows 已保护你的电脑（Windows protected your PC）」。这是**正常现象**，不代表文件有毒：

1. 点击提示框中的「**更多信息**」（"More info"）；
2. 再点击出现的「**仍要运行**」（"Run anyway"）按钮。

首个 Authenticode 签名版发布后：双击安装包不再有蓝色拦截，`exe` 属性 →
数字签名页签会显示发布者身份。低下载量阶段 Chrome/Edge 可能仍有
「不常下载」提示，随下载量积累自然消退。

> 若个别杀软误报，可将安装目录加入信任白名单；也欢迎先用上面第 2 步的哈希与官网比对。

## UAC 管理员授权

安装过程会弹出一次「用户账户控制」确认框，点「是」即可。程序默认安装在
`%LOCALAPPDATA%\QidiWork Workbench\`，卸载通过控制面板或开始菜单的「卸载」项。

## 安装后目录结构

```
QidiWork Workbench\
├── qidiwork-gui.exe    # 桌面工作台主程序
├── qidiwork.exe        # AI 内核（随包内置，自动被主程序拉起，勿单独删除）
└── uninstall.exe
```

## 更新

应用内「检查更新」已可用：设置 → 检查更新 → 发现新版本 → 下载 → 运行安装程序（下载后按 SHA-256 + Ed25519 校验，校验通过才允许运行）。如自动更新失败，也可从下载中心重新下载最新安装包覆盖安装，配置与会话数据不受影响。

## 常见问题

| 现象 | 处理 |
|---|---|
| 双击安装包无反应 | 任务管理器结束残留的 `QidiWork*setup*` 进程后重试；确认已点 SmartScreen 的「仍要运行」 |
| 打开后状态栏显示"未连接" | 说明内核未拉起：确认 `qidiwork.exe` 与主程序在同一目录；杀毒软件隔离区找回 |
| 对话无回复 | 先在设置面板确认 QIDI 账号登录状态；使用 API Key 模式时检查 Key 是否有效、网络可达所选模型服务商 |
| Win7 上报 0xc0000005 或「GetSystemTimePreciseAsFileTime 入口点找不到」 | 系统过旧（本产品需 Win10+），非文件损坏；换 Win10 及以上电脑 |
| Win10 上仍报 0xc0000005 或「入口点找不到」 | 先退出或卸载腾讯电脑管家等安全软件重试（2026-11-17 实测：管家钩子可致上述报错，退掉即正常），或将安装目录加入白名单 |
