// u3-sync: small uploader for Altare U3, used instead of the AWS CLI in CI.
//
//   u3-sync sync <local_dir> <key_prefix> [--delete]
//   u3-sync put  <local_file> <key>
//
// Env (same as doudou-aur-altare): S3_ENDPOINT, S3_REGION, S3_BUCKET,
// S3_ACCESS_KEY_ID / S3_ACCESS_KEY / AWS_ACCESS_KEY_ID,
// S3_SECRET_ACCESS_KEY / S3_SECRET_KEY / AWS_SECRET_ACCESS_KEY,
// optional S3_SESSION_TOKEN, S3_FORCE_PATH_STYLE (default true).
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt::Write;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::{env, fs};

use aws_config::{BehaviorVersion, Region};
use aws_credential_types::Credentials;
use aws_sdk_s3::Client as S3Client;
use aws_sdk_s3::config::{RequestChecksumCalculation, ResponseChecksumValidation};
use aws_sdk_s3::error::DisplayErrorContext;
use aws_sdk_s3::primitives::ByteStream;
use md5::{Digest, Md5};
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

type BoxError = Box<dyn Error>;

fn required_env(name: &str) -> Result<String, BoxError> {
    env::var(name)
        .ok()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("Missing environment variable: {name}").into())
}

fn optional_env(names: &[&str]) -> Option<String> {
    names
        .iter()
        .find_map(|name| env::var(name).ok().filter(|value| !value.is_empty()))
}

async fn build_s3_client() -> Result<S3Client, BoxError> {
    let endpoint = required_env("S3_ENDPOINT")?;
    let region = required_env("S3_REGION")?;

    let access_key = optional_env(&["S3_ACCESS_KEY_ID", "S3_ACCESS_KEY", "AWS_ACCESS_KEY_ID"]);
    let secret_key = optional_env(&[
        "S3_SECRET_ACCESS_KEY",
        "S3_SECRET_KEY",
        "AWS_SECRET_ACCESS_KEY",
    ]);
    let session_token = optional_env(&["S3_SESSION_TOKEN", "AWS_SESSION_TOKEN"]);

    let credentials = match (access_key, secret_key) {
        (Some(access), Some(secret)) => {
            Some(Credentials::new(
                access,
                secret,
                session_token,
                None,
                "Altare U3 environment",
            ))
        },
        (None, None) => {
            warn!("No explicit S3 credentials found; using AWS default credential chain");
            None
        },
        _ => {
            return Err(
                "Incomplete S3 credentials: access key and secret key must both exist".into(),
            );
        },
    };

    let mut loader = aws_config::defaults(BehaviorVersion::latest()).region(Region::new(region));

    if let Some(credentials) = credentials {
        loader = loader.credentials_provider(credentials);
    }

    let shared_config = loader.load().await;

    let force_path_style = env::var("S3_FORCE_PATH_STYLE")
        .unwrap_or_else(|_| "true".to_string())
        .parse::<bool>()?;

    let s3_config = aws_sdk_s3::config::Builder::from(&shared_config)
        .endpoint_url(endpoint)
        .force_path_style(force_path_style)
        // Only send checksums when the API requires them (safest for S3-compatible stores).
        .request_checksum_calculation(RequestChecksumCalculation::WhenRequired)
        .response_checksum_validation(ResponseChecksumValidation::WhenRequired)
        .build();

    Ok(S3Client::from_conf(s3_config))
}

fn content_type(key: &str) -> &'static str {
    match Path::new(key).extension().and_then(|ext| ext.to_str()) {
        Some("sig") => "application/pgp-signature",
        Some("gpg") => "application/pgp-keys",
        Some("gz") => "application/gzip",
        _ => "application/octet-stream",
    }
}

/// Repo databases are uploaded last so clients never see a database that
/// points at packages which have not been uploaded yet.
fn is_database(key: &str) -> bool {
    [
        ".db",
        ".db.sig",
        ".db.tar.gz",
        ".db.tar.gz.sig",
        ".files",
        ".files.sig",
        ".files.tar.gz",
        ".files.tar.gz.sig",
    ]
    .iter()
    .any(|suffix| key.ends_with(suffix))
}

fn collect_files(
    root: &Path,
    dir: &Path,
    out: &mut BTreeMap<String, PathBuf>,
) -> Result<(), BoxError> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        // metadata() follows symlinks, like `aws s3 sync` does.
        let meta = fs::metadata(&path)?;

        if meta.is_dir() {
            collect_files(root, &path, out)?;
        } else if meta.is_file() {
            let relative = path.strip_prefix(root)?;
            let parts = relative
                .components()
                .map(|part| part.as_os_str().to_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()
                .ok_or("Non-UTF-8 file name")?;

            out.insert(parts.join("/"), path);
        }
    }

    Ok(())
}

fn md5_hex(path: &Path) -> Result<String, BoxError> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Md5::new();
    let mut buffer = vec![0_u8; 1_048_576];

    loop {
        let read = file.read(&mut buffer)?;

        if read == 0 {
            break;
        }

        hasher.update(buffer.get(..read).ok_or("Read past buffer")?);
    }
    let mut hex = String::new();
    for byte in &hasher.finalize() {
        write!(hex, "{byte:02x}")?;
    }
    Ok(hex)
}

/// Returns key -> (size, etag without quotes) for everything under `prefix`.
async fn list_remote(
    client: &S3Client,
    bucket: &str,
    prefix: &str,
) -> Result<BTreeMap<String, (i64, String)>, BoxError> {
    let mut remote = BTreeMap::new();

    let mut pages = client
        .list_objects_v2()
        .bucket(bucket)
        .prefix(prefix)
        .into_paginator()
        .send();

    while let Some(page) = pages.next().await {
        let page = page.map_err(|err| format!("ListObjectsV2: {}", DisplayErrorContext(&err)))?;

        for object in page.contents() {
            if let Some(key) = object.key() {
                remote.insert(
                    key.to_owned(),
                    (
                        object.size().unwrap_or(0),
                        object.e_tag().unwrap_or("").trim_matches('"').to_owned(),
                    ),
                );
            }
        }
    }

    Ok(remote)
}

async fn upload(client: &S3Client, bucket: &str, key: &str, path: &Path) -> Result<(), BoxError> {
    let body = ByteStream::from_path(path).await?;

    client
        .put_object()
        .bucket(bucket)
        .key(key)
        .content_type(content_type(key))
        .body(body)
        .send()
        .await
        .map_err(|err| format!("PutObject {key}: {}", DisplayErrorContext(&err)))?;

    info!("uploaded {key}");

    Ok(())
}

async fn sync_dir(
    client: &S3Client,
    bucket: &str,
    dir: &Path,
    prefix: &str,
    delete: bool,
) -> Result<(), BoxError> {
    if delete && prefix.is_empty() {
        return Err("Refusing to use --delete without a key prefix".into());
    }

    let mut local = BTreeMap::new();
    collect_files(dir, dir, &mut local)?;

    let remote = list_remote(client, bucket, prefix).await?;

    let mut pending = Vec::new();

    for (relative, path) in &local {
        let key = format!("{prefix}{relative}");
        let size = i64::try_from(fs::metadata(path)?.len())?;

        let changed = match remote.get(&key) {
            Some((remote_size, remote_etag)) => {
                size != *remote_size || md5_hex(path)? != *remote_etag
            },
            None => true,
        };

        if changed {
            pending.push((key, path));
        }
    }

    // Packages and signatures first, repo databases last.
    pending.sort_by_key(|(key, _)| is_database(key));

    info!(
        "{} local file(s), {} to upload, {} on remote",
        local.len(),
        pending.len(),
        remote.len()
    );

    for (key, path) in &pending {
        upload(client, bucket, key, path).await?;
    }

    if delete {
        let wanted = local
            .keys()
            .map(|relative| format!("{prefix}{relative}"))
            .collect::<BTreeSet<_>>();

        for key in remote.keys().filter(|key| !wanted.contains(*key)) {
            client
                .delete_object()
                .bucket(bucket)
                .key(key)
                .send()
                .await
                .map_err(|err| format!("DeleteObject {key}: {}", DisplayErrorContext(&err)))?;

            info!("deleted {key}");
        }
    }

    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), BoxError> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let args = env::args().skip(1).collect::<Vec<_>>();
    let args = args.iter().map(String::as_str).collect::<Vec<_>>();

    let bucket = required_env("S3_BUCKET")?;
    let client = build_s3_client().await?;

    match args.as_slice() {
        ["sync", dir, prefix, rest @ ..] => {
            let delete = rest.contains(&"--delete");
            sync_dir(&client, &bucket, Path::new(dir), prefix, delete).await
        },
        ["put", file, key] => upload(&client, &bucket, key, Path::new(file)).await,
        _ => {
            Err(
                "Usage: u3-sync sync <dir> <key_prefix> [--delete] | u3-sync put <file> <key>"
                    .into(),
            )
        },
    }
}
