//! Finds credentials and settings in all the places where AWS's own tools look for them, and signs
//! requests.
//!
//! `reqsign` knows these places: environment variables, `~/.aws` with single sign-on and assumed roles,
//! containers and EC2 instances. It does its requests with our HTTP client.

use super::{S3Options, connections::Connections};
use aws_lc_rs::{digest, hmac};
use bytes::Bytes;
use http::{Request, Response, request::Parts};
use reqsign_aws_v4::{Credential, DefaultCredentialProvider, IMDSv2RegionProvider, ProcessCredentialProvider, RequestSigner, SharedConfig};
use reqsign_core::{
    CommandExecute, CommandOutput, Context, Error, FileRead, HttpSend, OsEnv, ProvideCredential, Result, SignRequest,
    SigningCredential, crypto::CryptoProvider,
};
use std::{io, time::Duration};
use tokio::sync::Mutex;

/// How long to wait for credentials.
const TIMEOUT: Duration = Duration::from_secs(10);

pub struct Account {
    pub options: S3Options,
    context: Context,
    /// What was found when it was needed for the first time, or when the previous ones ran out. The inner
    /// `None` means that there are no credentials.
    current: Mutex<Option<Option<Credential>>>,
}

impl Account {
    pub fn new(options: S3Options) -> Self {
        let context = Context::new().with_env(OsEnv).with_file_read(System).with_command_execute(System).with_http_send(System);
        Account { options, context: context.with_crypto(System), current: Default::default() }
    }

    /// The URL of a server other than Amazon's.
    pub async fn endpoint(&self) -> Result<Option<String>> {
        if let Some(endpoint) = self.options.endpoint.clone().or_else(|| self.context.env_var("AWS_ENDPOINT_URL_S3")) {
            return Ok(Some(endpoint));
        }
        Ok(SharedConfig::new().load(&self.context).await?.endpoint_url().map(String::from))
    }

    /// Where the bucket probably is.
    pub async fn region(&self) -> Result<String> {
        if let Some(region) = &self.options.region {
            return Ok(region.clone());
        }
        let config = SharedConfig::new();
        let config = if is_ec2() { config.with_imds(IMDSv2RegionProvider::new()) } else { config };
        Ok(config.resolve_region(&self.context).await?.unwrap_or_else(|| "us-east-1".into()))
    }

    /// Signs a request and returns true, unless there are no credentials.
    pub async fn sign(&self, request: &mut Parts, region: &str) -> Result<bool> {
        if !self.options.sign {
            return Ok(false);
        }
        let credential = self.credential().await?;
        RequestSigner::new("s3", region).sign_request(&self.context, request, credential.as_ref(), None).await?;
        Ok(credential.is_some())
    }

    async fn credential(&self) -> Result<Option<Credential>> {
        let mut current = self.current.lock().await;
        if let Some(found) = &*current
            && found.as_ref().is_none_or(|credential| credential.is_valid())
        {
            return Ok(found.clone());
        }
        Ok(current.insert(self.provider().await?.provide_credential(&self.context).await?).clone())
    }

    async fn provider(&self) -> Result<DefaultCredentialProvider> {
        let mut provider = DefaultCredentialProvider::builder();
        if !is_ec2() {
            provider = provider.no_imds();
        }
        // `reqsign` doesn't know credentials from `aws login`, but whoever has them also has the tool.
        if SharedConfig::new().load(&self.context).await?.get("login_session").is_some() {
            provider = provider.process(ProcessCredentialProvider::new().with_command("aws configure export-credentials --format process"));
        }
        Ok(provider.build())
    }
}

/// Whether to ask for the settings of the instance that this runs on. Elsewhere, nobody answers at that
/// address, and it would take a while to notice.
fn is_ec2() -> bool {
    std::fs::read_to_string("/sys/class/dmi/id/sys_vendor").is_ok_and(|vendor| vendor.trim() == "Amazon EC2")
}

/// What `reqsign` needs from us.
#[derive(Debug)]
struct System;

impl FileRead for System {
    async fn file_read(&self, path: &str) -> Result<Vec<u8>> {
        tokio::fs::read(path).await.map_err(|error| Error::unexpected(format!("{path}: {error}")))
    }
}

impl CommandExecute for System {
    async fn command_execute(&self, program: &str, args: &[&str]) -> Result<CommandOutput> {
        let mut command = std::process::Command::new(program);
        command.args(args);
        let output = tokio::task::spawn_blocking(move || command.output()).await.expect("starting a program doesn't panic");
        let output = output.map_err(|error| Error::unexpected(format!("{program}: {error}")))?;
        Ok(CommandOutput { status: output.status.code().unwrap_or(-1), stdout: output.stdout, stderr: output.stderr })
    }
}

impl HttpSend for System {
    async fn http_send(&self, request: Request<Bytes>) -> Result<Response<Bytes>> {
        let host = request.uri().host().unwrap_or_default().to_string();
        let send = async {
            let connections = Connections::new(request.uri(), TIMEOUT).ok_or(io::ErrorKind::InvalidInput)?;
            let (mut connection, response) = connections.send(&request).await?;
            let (head, length) = response.into_parts();
            Ok::<_, io::Error>(Response::from_parts(head, connection.body(length).await?.into()))
        };
        send.await.map_err(|error| Error::unexpected(format!("{host}: {error}")))
    }
}

impl CryptoProvider for System {
    fn sha1(&self, input: &[u8]) -> Result<[u8; 20]> {
        Ok(hash(&digest::SHA1_FOR_LEGACY_USE_ONLY, input))
    }

    fn sha256(&self, input: &[u8]) -> Result<[u8; 32]> {
        Ok(hash(&digest::SHA256, input))
    }

    fn hmac_sha1(&self, key: &[u8], input: &[u8]) -> Result<[u8; 20]> {
        Ok(keyed_hash(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, key, input))
    }

    fn hmac_sha256(&self, key: &[u8], input: &[u8]) -> Result<[u8; 32]> {
        Ok(keyed_hash(hmac::HMAC_SHA256, key, input))
    }
}

fn hash<const N: usize>(algorithm: &'static digest::Algorithm, input: &[u8]) -> [u8; N] {
    digest::digest(algorithm, input).as_ref().try_into().expect("the algorithm has this length")
}

fn keyed_hash<const N: usize>(algorithm: hmac::Algorithm, key: &[u8], input: &[u8]) -> [u8; N] {
    hmac::sign(&hmac::Key::new(algorithm, key), input).as_ref().try_into().expect("the algorithm has this length")
}
