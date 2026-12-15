use std::{
    env,
    io::{self, Write},
    process::{Command, Stdio},
};

use crate::{
    config::{check_path, required},
    invalid,
    spool::Job,
};

pub struct S3 {
    base: String,
    region: String,
    credentials: String,
}

fn base_url(endpoint: &str, bucket: &str, region: &str, path_style: bool) -> io::Result<String> {
    let endpoint = endpoint.trim_end_matches('/');
    check_path(endpoint)?;
    let (scheme, rest) = endpoint
        .split_once("://")
        .ok_or_else(|| invalid("invalid S3_ENDPOINT"))?;
    let host = rest.split('/').next().unwrap_or_default();
    if !matches!(scheme, "http" | "https")
        || host.is_empty()
        || rest.contains(['?', '#', '@', '\\'])
        || rest.chars().any(char::is_whitespace)
        || !bucket
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
        || matches!(bucket, "" | "." | "..")
        || !region
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        || region.is_empty()
    {
        return Err(invalid("invalid S3_ENDPOINT, S3_BUCKET or AWS_REGION"));
    }
    if path_style {
        Ok(format!("{endpoint}/{bucket}"))
    } else {
        Ok(format!("{scheme}://{bucket}.{rest}"))
    }
}

fn encode(key: &str) -> String {
    use std::fmt::Write;
    let mut url = String::new();
    for b in key.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            url.push(b as char);
        } else {
            write!(url, "%{b:02X}").unwrap();
        }
    }
    url
}

// curl reads the config through an anonymous pipe, never from argv or disk.
fn quote(s: &str) -> io::Result<String> {
    if s.chars().any(char::is_control) {
        return Err(invalid("invalid AWS credential"));
    }
    Ok(s.replace('\\', "\\\\").replace('"', "\\\""))
}

impl S3 {
    pub fn load() -> io::Result<Self> {
        let bucket = required("S3_BUCKET")?;
        let region = env::var("AWS_REGION").unwrap_or_else(|_| "us-east-1".into());
        let custom = env::var("S3_ENDPOINT").ok().filter(|s| !s.is_empty());
        let path_style = match env::var("S3_FORCE_PATH_STYLE").as_deref() {
            Ok("true") => true,
            Ok("false") => false,
            Err(_) | Ok("") => custom.is_some() || bucket.contains('.'),
            _ => return Err(invalid("S3_FORCE_PATH_STYLE must be true or false")),
        };
        let endpoint = custom.unwrap_or_else(|| format!("https://s3.{region}.amazonaws.com"));
        let base = base_url(&endpoint, &bucket, &region, path_style)?;
        let id = quote(&required("AWS_ACCESS_KEY_ID")?)?;
        let secret = quote(&required("AWS_SECRET_ACCESS_KEY")?)?;
        let mut credentials = format!("user = \"{id}:{secret}\"\n");
        if let Ok(token) = env::var("AWS_SESSION_TOKEN")
            && !token.is_empty()
        {
            credentials += &format!("header = \"x-amz-security-token: {}\"\n", quote(&token)?);
        }
        Ok(Self {
            base,
            region,
            credentials,
        })
    }

    pub fn put(&self, job: &Job) -> io::Result<()> {
        self.put_with(job, &mut Command::new("curl"))
    }

    fn put_with(&self, job: &Job, command: &mut Command) -> io::Result<()> {
        // Queued keys can predate the startup validation.
        check_path(&job.key)?;
        let url = format!("{}/{}", self.base, encode(&job.key));
        let mut child = command
            .args([
                "-q",
                "--silent",
                "--show-error",
                "--globoff",
                "--connect-timeout",
                "10",
                "--max-time",
                "300",
                "--output",
                "/dev/null",
                "--write-out",
                "%{http_code}",
                "--aws-sigv4",
                &format!("aws:amz:{}:s3", self.region),
                "--header",
                "x-amz-content-sha256: UNSIGNED-PAYLOAD",
                "--header",
                "Content-Type: application/gzip",
                "--config",
                "-",
                "--upload-file",
            ])
            .arg(job.file())
            .arg("--url")
            .arg(url)
            .env_remove("AWS_ACCESS_KEY_ID")
            .env_remove("AWS_SECRET_ACCESS_KEY")
            .env_remove("AWS_SESSION_TOKEN")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let sent = child
            .stdin
            .take()
            .unwrap()
            .write_all(self.credentials.as_bytes());
        let result = child.wait_with_output()?;
        sent?;
        let status = String::from_utf8_lossy(&result.stdout);
        if !result.status.success() || !matches!(status.parse::<u16>(), Ok(200..=299)) {
            return Err(io::Error::other(format!(
                "PUT failed (HTTP {status}, {})",
                result.status
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn put_requires_http_success_and_clean_exit() {
        let client = S3 {
            base: "https://example.org/bucket".into(),
            region: "region".into(),
            credentials: "user = \"id:secret\"\n".into(),
        };
        let job = Job {
            dir: "/data/file".into(),
            key: "log name.gz".into(),
        };
        for (code, exit, ok) in [
            (200, 0, true),
            (204, 0, true),
            (200, 28, false),
            (301, 0, false),
            (403, 0, false),
            (503, 0, false),
        ] {
            let mut curl = Command::new("sh");
            curl.args(["-c", r#"
                read -r line
                test "$line" = 'user = "id:secret"' || exit 1
                case "$*" in *secret*) exit 2;; esac
                case "$*" in *--path-as-is*) exit 43;; esac
                case "$*" in *"--aws-sigv4 aws:amz:region:s3"*) ;; *) exit 4;; esac
                case "$*" in
                    *"--upload-file /data/file/ready.gz --url https://example.org/bucket/log%20name.gz") ;;
                    *) exit 3;;
                esac
                printf '%s' "$CODE"
                exit "$EXIT"
            "#, "curl"]).env("CODE", code.to_string()).env("EXIT", exit.to_string());
            assert_eq!(
                client.put_with(&job, &mut curl).is_ok(),
                ok,
                "{code}/{exit}"
            );
        }
    }

    #[test]
    fn urls() -> io::Result<()> {
        assert_eq!(
            base_url("http://localhost:9000/s3/", "logs", "auto", true)?,
            "http://localhost:9000/s3/logs"
        );
        assert_eq!(
            base_url(
                "https://s3.us-east-1.amazonaws.com",
                "logs",
                "us-east-1",
                false
            )?,
            "https://logs.s3.us-east-1.amazonaws.com"
        );
        assert_eq!(
            encode("year=2026/a +#%/元.gz"),
            "year%3D2026/a%20%2B%23%25/%E5%85%83.gz"
        );
        assert!(base_url("file:///tmp", "logs", "auto", true).is_err());
        assert!(base_url("https://example.org/a/../b", "logs", "auto", true).is_err());
        assert!(quote("abc\nurl=x").is_err());
        Ok(())
    }
}
