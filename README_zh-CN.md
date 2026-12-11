# Leinux

基于 Rust、GTK4 与 libadwaita 开发的雷神加速器 x86_64 Linux 原生客户端，集成原生桌面界面、`lgd` 命令行工具与 `cgroup v2` 策略路由守护进程。

## 使用

- `lgd` — 打开原生 GTK4 控制面板
- `lgd [-a 区服] <命令...>` — 进程树专享加速，退出自动暂停时长（Steam 启动选项填 `lgd %command%`）
- `lgd --login` / `--list` / `--start [区服]` / `--switch-node` / `--pause` / `--stop` / `--status` / `--port <端口>`

## 安装

```bash
# Arch Linux ([aslz] 源)
sudo pacman -Sy leinux-bin

# 通用 Linux
git clone https://github.com/AsabaLazy/Leinux.git && cd Leinux && sudo ./install.sh
```

## 许可证

原创代码采用 [MIT License](LICENSE)，第三方闭源组件说明见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。
