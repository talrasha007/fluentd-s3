use std::{
    env,
    fs::File,
    io::{self, Read},
    net::SocketAddr,
    path::PathBuf,
};

use crate::invalid;

pub struct Config {
    pub listen: SocketAddr,
    pub dir: PathBuf,
    pub max_size: u64,
    pub max_files: usize,
    pub period: u64,
    pub level: u8,
    pub key: String,
}

pub fn required(name: &str) -> io::Result<String> {
    env::var(name)
        .ok()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| invalid(format!("missing environment variable {name}")))
}

fn setting(name: &str, default: &str) -> String {
    env::var(name).unwrap_or_else(|_| default.into())
}

impl Config {
    pub fn load() -> io::Result<Self> {
        let key = required("S3_KEY")?;
        expand(&key, 0, &"0".repeat(36))?;
        let level = setting("GZIP_LEVEL", "1")
            .parse()
            .ok()
            .filter(|&v| v <= 9)
            .ok_or_else(|| invalid("GZIP_LEVEL must be 0..9"))?;
        let max_files = setting("MAX_FILES", "8")
            .parse()
            .ok()
            .filter(|&n| n > 0)
            .ok_or_else(|| invalid("MAX_FILES must be positive"))?;
        Ok(Self {
            listen: setting("LISTEN_ADDR", "127.0.0.1:24224")
                .parse()
                .map_err(|_| invalid("invalid LISTEN_ADDR"))?,
            dir: setting("DATA_DIR", "/data").into(),
            max_size: size(&setting("MAX_FILE_SIZE", "192MB"))?,
            max_files,
            level,
            key,
            period: match setting("ROTATION", "hour").as_str() {
                "minute" => 60,
                "hour" => 3600,
                "day" => 86400,
                _ => return Err(invalid("ROTATION must be minute, hour or day")),
            },
        })
    }
}

fn size(input: &str) -> io::Result<u64> {
    let input = input.trim().to_ascii_uppercase();
    let (digits, unit) = input.split_at(
        input
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(input.len()),
    );
    let scale = match unit.trim() {
        "" | "B" => 1,
        "K" | "KB" | "KIB" => 1024,
        "M" | "MB" | "MIB" => 1024 * 1024,
        "G" | "GB" | "GIB" => 1024 * 1024 * 1024,
        _ => return Err(invalid("invalid MAX_FILE_SIZE unit")),
    };
    digits
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(scale))
        .filter(|&n| n > 0)
        .ok_or_else(|| invalid("invalid MAX_FILE_SIZE"))
}

pub fn uuid() -> io::Result<String> {
    let mut bytes = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex = format!("{:032x}", u128::from_be_bytes(bytes));
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
}

// Called only when opening a file. All date components refer to the same UTC instant.
fn date(seconds: u64) -> (u64, usize, u64) {
    let mut days = seconds / 86400;
    for year in 1970.. {
        let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        let length = if leap { 366 } else { 365 };
        if days < length {
            let february = if leap { 29 } else { 28 };
            let months = [31, february, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
            for (i, n) in months.into_iter().enumerate() {
                if days < n {
                    return (year, i + 1, days + 1);
                }
                days -= n;
            }
        }
        days -= length;
    }
    unreachable!()
}

// SigV4 requires curl's normal URL handling. Never silently rewrite an S3 key.
pub fn check_path(path: &str) -> io::Result<()> {
    if path.split('/').any(|segment| matches!(segment, "." | "..")) {
        return Err(invalid("S3 paths cannot contain . or .. segments"));
    }
    Ok(())
}

pub fn expand(template: &str, now: u64, id: &str) -> io::Result<String> {
    let (year, month, day) = date(now);
    let mut key = String::new();
    let mut rest = template.trim_start_matches('/');
    while let Some((prefix, tail)) = rest.split_once('{') {
        let (name, suffix) = tail
            .split_once('}')
            .ok_or_else(|| invalid("unclosed S3_KEY macro"))?;
        if prefix.contains('}') || name.is_empty() || name.contains(['{', '=']) {
            return Err(invalid("invalid S3_KEY macro"));
        }
        key.push_str(prefix);
        key.push_str(&match name {
            "YYYY" => format!("{year:04}"),
            "YY" => format!("{:02}", year % 100),
            "MM" => format!("{month:02}"),
            "DD" => format!("{day:02}"),
            "HOUR" => format!("{:02}", now / 3600 % 24),
            "MINUTE" => format!("{:02}", now / 60 % 60),
            "SECOND" => format!("{:02}", now % 60),
            "UUID" => id.to_owned(),
            name => required(name)?,
        });
        rest = suffix;
    }
    key.push_str(rest);
    check_path(&key)?;
    if rest.contains('}') || key.is_empty() || key.len() > 1024 || key.ends_with('/') {
        return Err(invalid(
            "invalid S3_KEY (expected a file key of 1..1024 bytes)",
        ));
    }
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(size("192MB").unwrap(), 192 << 20);
        assert_eq!(size("4kiB").unwrap(), 4096);
        for s in ["0", "-1", "9TB", "18446744073709551615GB"] {
            assert!(size(s).is_err());
        }
    }

    #[test]
    fn template() {
        let key = expand(
            "/{YYYY}/{YY}/{MM}/{DD}/{HOUR}{MINUTE}{SECOND}/{CARGO_PKG_NAME}/{UUID}-{UUID}",
            1709251199,
            "id",
        )
        .unwrap();
        assert_eq!(key, "2024/24/02/29/235959/fluentd-s3/id-id");
        assert_eq!(date(1709251200), (2024, 3, 1));
        assert!(expand("{MISSING_VAR_9123}", 0, "").is_err());
        assert!(expand("{UUID", 0, "").is_err());
        assert!(expand("logs/../file.gz", 0, "").is_err());
        assert!(expand("logs/./file.gz", 0, "").is_err());
    }
}
