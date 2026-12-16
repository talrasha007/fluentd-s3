# fluentd-s3

English | [简体中文](README_CN.md)

A lightweight Rust service that collects logs from Docker’s `fluentd` logging driver, compresses them with gzip, and uploads them to S3.

**Low memory use under load.** In a local stress test with uploads paused, fluentd-s3 processed one million 1 KiB log messages and filled the default eight-file queue. The queue used **less than 2 KiB of memory**. Compressed logs stay on disk, so the queue holds only file paths and S3 object keys.

> The test ran on macOS ARM64 with the example key template and simulated hourly rotation. The queue structure and its storage for entries, paths, and keys totaled 1,624 bytes. This measures queue metadata only. Total process memory also includes gzip buffers, network connections, and log batches in progress.

The service streams each record’s `log` field into a local gzip file. It closes the file when it reaches the compressed size limit or the next UTC rotation boundary. A dedicated thread uploads files in order, using one PutObject request per file and retrying the entire file on failure.

## Deploy with Docker Compose

On a Linux host, save [compose.example.yml](compose.example.yml) and create a `.env` file alongside it. Restrict read access to the deployment user. Provide credentials with `s3:PutObject` permission for the target bucket prefix.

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

Add the following logging configuration to your application service. The example collector uses host networking and listens only on the loopback interface. Keep asynchronous logging enabled so applications can start while the collector is restarting.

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

`fluentd-buffer-limit` caps the number of log records in the driver’s asynchronous queue. Docker also maintains a separate `4m` non-blocking buffer. When that buffer fills up, Docker drops new logs to keep the application running.

### Migrate from Fluent Bit

Let Fluent Bit drain its backlog, then stop it and disable any scheduled restarts to free port 24224. Keep the old volume until you confirm that uploads have finished. fluentd-s3 uses a separate volume and cannot resume Fluent Bit queues or multipart uploads. The new files decompress to plain text. Update downstream consumers that expect JSON fields such as `timestamp` or `log`.

## S3-compatible storage

Set `S3_ENDPOINT` to the service URL, optionally including a port and path prefix. Supply the bucket name in `S3_BUCKET` and the object key in `S3_KEY`. Set `AWS_REGION` to the region your provider requires for SigV4 signing. Use HTTPS where possible.

```dotenv
# Local MinIO
S3_ENDPOINT=http://127.0.0.1:9000
AWS_REGION=us-east-1
```

```dotenv
# Cloudflare R2 — replace ACCOUNT_ID with your account ID
S3_ENDPOINT=https://ACCOUNT_ID.r2.cloudflarestorage.com
AWS_REGION=auto
```

Custom endpoints default to `https://endpoint/bucket/key`. Set `S3_FORCE_PATH_STYLE=false` if your provider requires `https://bucket.endpoint/key`. The service must accept SigV4 and `UNSIGNED-PAYLOAD`. The uploader does not follow HTTP redirects.

## Environment variables

| Variable | Default | Description |
| --- | --- | --- |
| `LISTEN_ADDR` | `127.0.0.1:24224` | TCP address for Fluent Forward |
| `DATA_DIR` | `/data` | Persistent storage directory. Only one process can use it at a time. The image runs as UID/GID 10001. |
| `MAX_FILE_SIZE` | `192MB` | Rotate at this compressed size. Bare numbers mean bytes. KB, MB, and GB use powers of 1024. |
| `MAX_FILES` | `8` | Maximum number of local files, including the active file, queued files, and any file being uploaded |
| `ROTATION` | `hour` | Rotate at the start of each UTC `minute`, `hour`, or `day` |
| `GZIP_LEVEL` | `1` | zlib compression level from 0 to 9 |
| `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` | Required | Signing credentials |
| `AWS_SESSION_TOKEN` | Empty | Session token for temporary credentials |
| `AWS_REGION` | `us-east-1` | Signing region |
| `S3_BUCKET` | Required | Name of an existing bucket |
| `S3_ENDPOINT` | Empty | Defaults to the regional AWS endpoint |
| `S3_FORCE_PATH_STYLE` | Automatic | `true` puts the bucket in the path. `false` uses a subdomain. Automatic mode uses the path for custom endpoints or bucket names containing dots. |
| `S3_KEY` | Required | Complete object key template, including the filename and extension |

### Object key template

The Compose example uses this template.

```text
xray-logs/year={YYYY}/month={MM}/day={DD}/hour={HOUR}/type={TYPE}/host={HOST_NAME}/{UUID}.gz
```

- Time placeholders use the UTC time when the collector creates the file. `{YYYY}` uses four digits. `{YY}`, `{MM}`, `{DD}`, `{HOUR}`, `{MINUTE}`, and `{SECOND}` use two digits each. Late logs go into the period when they arrive.
- Each file gets one `{UUID}`. Repeated references in the same key use the same value. Other placeholders such as `{HOST_NAME}` read process environment variables. A missing or empty variable prevents startup. Leading slashes are stripped from the key.
- **Make each key unique**, especially when size limits can split one time period into several files. The collector adds no suffix. Reusing a key can overwrite an existing object. The collector saves the key locally when it creates the file and reuses it across retries and restarts.
- Avoid standalone `.` or `..` path segments in endpoints and keys. The collector rejects them because curl could rewrite the path before signing. Dots in filenames are fine.
- After a restart, queued files use the currently configured endpoint and bucket. Drain the queue before changing destinations.

## Log handling and recovery

- **Input.** The collector supports [Fluent Forward v1](https://github.com/fluent/fluentd/wiki/Forward-Protocol-Specification-v1) Message, Forward, PackedForward, and gzip CompressedPackedForward frames, with integer or EventTime timestamps. All tags share one file. The collector preserves the bytes of each `log` value and appends an LF if needed. A missing `log` field or a value other than a string or binary data causes an error and closes the connection.
- **Network and limits.** The listener accepts unauthenticated plaintext TCP. Keep it off untrusted networks. It allows up to 64 connections. Each frame and each decompressed batch has a separate 16 MiB limit. A batch can contain up to 100,000 records.
- **Acknowledgments.** If the sender supplies a `chunk` ID, the collector sends an ACK after writing and flushing the local gzip stream. Otherwise, it flushes about once a second. An ACK guarantees neither recovery after power loss nor delivery to S3. Sender retries can produce duplicate logs.
- **Rotation.** The collector checks file size after each record. Allow room below the storage provider’s single-PUT limit for the final record and gzip trailer. Time-based rotation closes the active file even if no new logs arrive. The collector creates no files while idle.
- **Uploads and retries.** The uploader reads directly from disk. The connection timeout is 10 seconds and the overall request timeout is 300 seconds. Retries continue indefinitely, starting at 1 second and doubling up to 60 seconds. A successful transfer with an HTTP 2xx response clears the uploaded file. When the queue fills up, the collector deletes the oldest file and logs a warning to make room for new logs. A PUT already in progress may still finish.
- **Shutdown and recovery.** On SIGTERM or SIGINT, the collector closes the active file and leaves pending files for the next start. Each `file-*` directory contains the object key in `key` and either `active.gz` or `ready.gz`. After a crash, the collector tries to recompress complete, readable lines and discards any trailing partial line. Recovery requires extra temporary disk space. Local I/O errors cause the process to exit and leave files in place. Use a persistent volume and automatic restarts.

## Build, test, and publish

Build with Rust 1.89+ and system zlib. On Debian, install `zlib1g-dev`. At runtime, install CA certificates and a version of curl that supports [AWS SigV4](https://curl.se/libcurl/c/CURLOPT_AWS_SIGV4.html). The Dockerfile installs these dependencies.

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --release --locked
```

The Linux Docker end-to-end test uses a local mock S3 server. It checks the Docker logging driver, ACKs, gzip contents, request signing, retries, file deletion, and upload recovery after a restart.

```sh
docker build -t fluentd-s3:test .
python3 tests/e2e.py
```

The [GitHub Actions workflow](.github/workflows/image.yml) runs only when a GitHub Release is published. After tests pass, it uses `GITHUB_TOKEN` to push `linux/amd64` and `linux/arm64` images to `ghcr.io/talrasha007/fluentd-s3`, tagged with the release’s Git tag and `latest`.
