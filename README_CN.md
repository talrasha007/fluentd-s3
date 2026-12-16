# fluentd-s3

[English](README.md) | 简体中文

fluentd-s3 是一个用 Rust 编写的轻量级日志采集服务，接收 Docker `fluentd` 日志，使用 gzip 压缩后上传到 S3。

**高负载下依然省内存。** 本地压测中，暂停上传并连续处理 100 万条 1 KiB 日志后，默认队列积满 8 个文件，**队列内存占用仍不到 2 KiB**。压缩文件保存在磁盘上，内存中的队列只记录文件路径和 S3 对象键。

> 测试在 macOS ARM64 上使用示例对象键模板，按模拟的 UTC 整点轮转。队列结构、条目、路径和对象键合计占用 1,624 字节。该数值仅统计队列元数据。进程总内存还包括 gzip 缓冲区、网络连接和正在处理的日志批次等。

采集端将每条记录的 `log` 字段流式压缩到本地 gzip 文件。达到压缩大小或 UTC 时间边界时关闭文件，由独立线程按顺序上传到 S3。每个文件只用一次 PutObject，失败时重试整个文件。

## 用 Docker Compose 部署

在 Linux 主机上使用 [compose.example.yml](compose.example.yml)。在同目录创建仅部署用户可读的 `.env`，填入自己的配置。访问密钥需要目标桶对应前缀的 `s3:PutObject` 权限。

```dotenv
AWS_ACCESS_KEY_ID=your-access-key
AWS_SECRET_ACCESS_KEY=your-secret-key
AWS_REGION=us-east-1
S3_BUCKET=xray-access-log
HOST_NAME=node-01
TYPE=example
```

```sh
docker compose -f compose.example.yml up -d
docker compose -f compose.example.yml logs -f fluentd-s3
```

应用容器沿用 Docker 的日志驱动配置。示例使用宿主机网络，接收端仅监听回环地址。保持异步模式，避免采集端重启影响应用启动。

```yaml
logging:
  driver: fluentd
  options:
    fluentd-address: "127.0.0.1:24224"
    fluentd-async: "true"
    fluentd-buffer-limit: "16384"
    fluentd-retry-wait: "1s"
    mode: "non-blocking"
    max-buffer-size: "4m"
    tag: "xray"
```

`fluentd-buffer-limit` 限制驱动异步队列中的日志条数。Docker 另有 `4m` 的非阻塞缓冲区，缓冲区满时丢弃新日志，避免阻塞应用。

从 Fluent Bit 切换时，先让旧服务排空积压，再停用旧服务和定时重启任务，释放 24224 端口。保留旧数据卷直到确认上传完成。新服务使用独立卷，不能续传 Fluent Bit 的队列或 multipart 任务。新文件解压后是原始文本，下游如果依赖 JSON 中的 `timestamp` 或 `log` 字段，需要同步调整。

## S3 兼容存储

设置 `S3_ENDPOINT` 为服务 URL，可带端口和路径前缀。桶名和对象路径分别由 `S3_BUCKET` 和 `S3_KEY` 提供。区域按服务商要求设置，参与 SigV4 签名。建议使用 HTTPS。

```dotenv
# 本机 MinIO
S3_ENDPOINT=http://127.0.0.1:9000
AWS_REGION=us-east-1
```

```dotenv
# Cloudflare R2，替换账户 ID
S3_ENDPOINT=https://ACCOUNT_ID.r2.cloudflarestorage.com
AWS_REGION=auto
```

自定义端点默认使用 `https://endpoint/bucket/key`。若服务商要求 `https://bucket.endpoint/key`，请设置 `S3_FORCE_PATH_STYLE=false`。服务端需接受 SigV4 和 `UNSIGNED-PAYLOAD`。不会跟随 HTTP 重定向。

## 环境变量

| 变量 | 默认值 | 用途 |
| --- | --- | --- |
| `LISTEN_ADDR` | `127.0.0.1:24224` | Forward TCP 监听地址 |
| `DATA_DIR` | `/data` | 持久化目录，同一目录只允许一个进程使用。镜像以 UID/GID 10001 运行 |
| `MAX_FILE_SIZE` | `192MB` | 压缩后轮转阈值。纯数字按字节计，KB、MB、GB 按 1024 进位 |
| `MAX_FILES` | `8` | 本地日志文件总上限，包含正在写入、等待上传和上传中的文件 |
| `ROTATION` | `hour` | `minute`、`hour` 或 `day`，对齐 UTC 整分、整点或零点 |
| `GZIP_LEVEL` | `1` | zlib 压缩等级 0 到 9 |
| `AWS_ACCESS_KEY_ID`、`AWS_SECRET_ACCESS_KEY` | 必填 | 签名凭据 |
| `AWS_SESSION_TOKEN` | 空 | 临时凭据的令牌 |
| `AWS_REGION` | `us-east-1` | 签名区域 |
| `S3_BUCKET` | 必填 | 已创建的桶 |
| `S3_ENDPOINT` | 空 | 为空时使用 AWS 区域端点 |
| `S3_FORCE_PATH_STYLE` | 自动 | `true` 使用路径形式，`false` 使用桶名子域名。自定义端点或桶名含点时自动用路径形式 |
| `S3_KEY` | 必填 | 完整对象键模板，包含文件名和扩展名 |

示例中的对象键模板为

```text
xray-logs/year={YYYY}/month={MM}/day={DD}/hour={HOUR}/type={TYPE}/host={HOST_NAME}/{UUID}.gz
```

- 时间宏使用接收端创建文件时的 UTC 时间。`{YYYY}` 为四位年份，`{YY}`、`{MM}`、`{DD}`、`{HOUR}`、`{MINUTE}`、`{SECOND}` 均为两位数字。延迟送达的日志进入接收时段。
- 每个文件生成一个 `{UUID}`，同一模板中多次引用取相同值。其他 `{名称}` 读取进程环境变量，缺失或为空时启动失败。模板开头的斜线会移除。
- 对象键在创建时写入本地，重试和重启都沿用原值。**请自行保证唯一性**，尤其是同一时间段内按大小切出的多个文件。不会自动追加后缀。同名 PUT 可能覆盖已有对象。
- 端点和对象键不能包含单独的 `.` 或 `..` 路径段，以免 curl 在签名前改写路径。文件名中的点不受影响。
- 重启后使用当前端点和桶。切换目的地前应先排空旧队列。

## 收集与故障行为

- 支持 [Fluent Forward v1](https://github.com/fluent/fluentd/wiki/Forward-Protocol-Specification-v1) 的 Message、Forward、PackedForward 和 gzip CompressedPackedForward，以及整数时间和 EventTime。所有 tag 共用一个文件。保留 `log` 的原始字节，缺少换行时补一个 LF。缺少字符串或二进制 `log` 的帧会报错并断开连接。
- 仅接收无认证的明文 TCP，勿暴露给不可信网络。最多 64 个连接。单帧和解压后的批次分别限制为 16 MiB，每批最多 100000 条记录。
- 收到 `chunk` 时，写入并刷新本地压缩流后回复 ACK。没有 ACK 请求时约每秒刷新一次。ACK 不保证断电后可恢复，也不代表已经上传。发送端重试可能产生重复日志。
- 每条记录写完后检查大小，单条日志和 gzip 尾部可能使实际大小略超阈值。请为存储后端的单次 PUT 限制预留空间。即使没有新日志也会按时关闭当前文件，空闲时不创建新文件。
- 上传线程直接从磁盘读取文件。连接超时 10 秒，单次请求最长 300 秒。失败后按 1、2、4 秒逐步退避，最长 60 秒，持续重试。只有传输成功且 HTTP 返回 2xx 才清理已上传文件。队列满时优先接收新日志，删除最老的文件并输出告警。已经开始的 PUT 仍可能完成。
- 收到 SIGTERM 或 SIGINT 时关闭当前文件，剩余队列留到下次启动。每个 `file-*` 目录包含对象键 `key` 和 `active.gz` 或 `ready.gz`。意外退出后尝试重新压缩可读取的完整行，丢弃末尾残行。恢复过程需要额外临时磁盘空间。遇到本地 I/O 错误会退出并保留现场，建议配合持久卷和自动重启。

## 构建、测试和发布

使用 Rust 1.89+ 和系统 zlib。在 Debian 上安装 `zlib1g-dev`，运行时需要支持 [AWS SigV4](https://curl.se/libcurl/c/CURLOPT_AWS_SIGV4.html) 的 curl 和 CA 证书。Dockerfile 已安装这些依赖。

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --release --locked
```

Linux Docker 端到端测试使用本机模拟 S3，检查 Docker 日志驱动、ACK、gzip 内容、签名、失败重试、删除和重启续传。

```sh
docker build -t fluentd-s3:test .
python3 tests/e2e.py
```

[GitHub Actions](.github/workflows/image.yml) 仅在发布 GitHub Release 时运行。测试通过后，工作流使用 `GITHUB_TOKEN` 将 `linux/amd64` 和 `linux/arm64` 镜像推送到 `ghcr.io/talrasha007/fluentd-s3`，标签为 Release 的 Git 标签和 `latest`。
