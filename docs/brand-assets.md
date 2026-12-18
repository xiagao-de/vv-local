# 品牌素材（VV近程 / vv-local）

VV近程（`vv-local`）采用 **Indigo Wing（蓝紫叠翼双 V）** 视觉体系：深邃皇家靛蓝玻璃圆角方盾（`#5B53F0` → `#3B31B4` → `#19164B`）搭配交叠切角冰蓝/珍珠白双 **V** 徽标，适配深色 Obsidian 控制中心与 GitHub 浅/深色主题。

| 文件 | 用途 |
|---|---|
| `assets/icon.ico`、`assets/icon-256.png` | Windows 程序、安装程序、任务栏与窗口图标 |
| `packaging/macos/icon-1024.png` | macOS 应用图标（遵循 Apple HIG `824×824` 圆角安全区留白，自动生成 `.icns`） |
| `assets/tray/{light,dark}-{idle,controlled,disabled}.ico` | Windows 托盘图标（浅色/深色任务栏、空闲/受控红点/禁用灰态） |
| `assets/brand/mark.png`、`assets/brand/wordmark.png` | 侧栏、登录卡片与加载页的双 V 图形与 `vv-local` 字标（纯白透明底，绘制时动态着色） |
| `assets/brand/horizontal-light.svg`、`horizontal-dark.svg` | README 页眉横版组合徽标（纯矢量路径，无字体依赖） |
| `server/web/public/*`、`server/web/src/ui/BrandLogo.tsx` | 自建服务端网页端的 favicon、PWA 图标与页眉徽标 |
