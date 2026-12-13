# tv6-weread

视界 Alpine（Tolino Vision 6）上的**独立**微信读书客户端。用 Rust 重新实现，参考 [finlater/weread.koplugin](https://github.com/finlater/weread.koplugin) v1.7.1 的协议、登录、书架、章节拉取、进度同步和正文解码行为。

本程序是单独的二进制，不嵌入启动器或 Plato 进程，也不依赖 KOReader。许可证为 **AGPL-3.0-only**，说明见本目录 `NOTICE`。

微信读书的服务、商标与内容仍归其权利人所有。本客户端仅供个人学习与研究。

## 主路径（已实现）

- 微信扫码登录（含手机验证码 OTP）
- 书架列表、翻页
- 打开书籍、按章拉取并解码内容分片、本地分页阅读
- 打开书籍、按章拉取并解码内容分片、本地分页阅读（点屏幕两侧或实体键翻页）
- 阅读菜单：字体、字号（默认 16 磅）、上一章 / 下一章、同步进度
- 阅读进度本机保存 + 云端同步，本机与云端不一致时询问
- 章节正文缓存写在数据目录，不写 `/opt`
- 主机 mock 服务与 PPM 预览，无需真实微信号

## 对照原插件仍缺的部分

原插件在 KOReader 里还有许多能力，本版本尚未覆盖，例如：划线与想法、书签、书城搜索与下载 EPUB、封面图、公众号文章、听书、多账号、页边距与行距、词汇与书评、定时续期 cookie 的完整策略等。Cookie 续期接口已封装，但阅读主路径里尚未自动定期调用。

## 数据目录

默认顺序：

1. `--data-dir` 或环境变量 `TV6_WEREAD_HOME`
2. 设备上若存在 `/mnt/onboard`，则使用 `/mnt/onboard/weread`
3. 主机则使用临时目录下的 `tv6-weread-data`

会话、cookie、API Key 写在该目录的 `settings.json`（权限 `0600`），缓存在 `cache/`。不要把数据目录放在 `/opt` 或较小的 cache 分区。请勿提交该目录。

## 主机构建与预览

在 `tv6-launcher` 仓库根目录：

```sh
cargo test -p tv6-weread
cargo run -p tv6-weread -- --mock --preview out/tv6-weread
```

`--mock` 启动内置 HTTP mock，不会登录真实微信账号。`--preview` 会走完登录、书架、翻页并写出 PPM：

- `weread-login.ppm`
- `weread-shelf.ppm`
- `weread-reader.ppm`
- `weread-reader-2.ppm`

`TV6_HAL=device` 时在设备 framebuffer 上运行。主机默认把单帧写到 `out/tv6-weread` 后退出；设置 `TV6_INTERACTIVE=1` 可保持事件循环。

## 交叉编译（设备）

目标：`armv7-unknown-linux-musleabihf`（动态链接 `ld-musl-armhf`）。

```sh
export PATH="/home/chen/Downloads/tv6-alpine/koreader-staging/plato-gates/musl-gnu-alias/bin:$PATH"
cargo build -p tv6-weread --release --target armv7-unknown-linux-musleabihf
```

产物在 `target/armv7-unknown-linux-musleabihf/release/tv6-weread`。工作区已配置 linker 与 rustflags（`+v7,+vfp3,+neon,-crt-static`，dynamic linker `/lib/ld-musl-armhf.so.1`）。

## 从启动器打开

启动器应用页已有「微信读书」。设备上由 `/opt/tv6-weread/run-weread.sh` 拉起，源码是仓库里的 `scripts/run-weread.sh`。启动器会等这个进程退出，这样 `S13launcher` 不会在阅读过程中把启动器再拉起来抢屏幕。

程序可以放在 `/opt/tv6-weread/tv6-weread`，数据必须在 `/mnt/onboard/weread`（或 `TV6_WEREAD_HOME`）。不要把 cookie 或 API Key 拷回仓库。更换设备上的二进制前先备份，并且只在得到同意后再部署。
