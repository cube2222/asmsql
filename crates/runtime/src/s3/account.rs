//! Finds credentials and settings in all the places where AWS's own tools look for them, and signs
//! requests.
//!
//! `reqsign` knows these places: environment variables, `~/.aws` with single sign-on and assumed roles,
//! containers and EC2 instances. It does its requests with our HTTP client.

use super::S3Options;
use crate::web::{SMALL_BODY, connections::Connections};
use aws_lc_rs::{digest, hmac};
use bytes::Bytes;
use http::{Request, Response, request::Parts};
use reqsign_aws_v4::{Credential, DefaultCredentialProvider, IMDSv2RegionProvider, ProcessCredentialProvider, RequestSigner, SharedConfig};
use reqsign_core::{
    CommandExecute, CommandOutput, Context, Env, Error, FileRead, HttpSend, OsEnv, ProvideCredential, Result, SignRequest,
    SigningCredential, crypto::CryptoProvider,
};
use std::{io, time::Duration};
use tokio::sync::Mutex;

/// How long to wait for credentials.
const TIMEOUT: Duration = Duration::from_secs(10);

pub struct Account {
    pub options: S3Options,
    context: Context,
    /// Whether to ask the EC2 instance that this runs on for its settings.
    on_ec2: bool,
    /// What was found when it was needed for the first time, or when the previous ones ran out. The inner
    /// `None` means that there are no credentials.
    current: Mutex<Option<Option<Credential>>>,
}

impl Account {
    pub fn new(options: S3Options) -> Self {
        Self::with_env(options, OsEnv, is_ec2())
    }

    fn with_env(options: S3Options, env: impl Env, on_ec2: bool) -> Self {
        let context = Context::new().with_env(env).with_file_read(System).with_command_execute(System).with_http_send(System);
        Account { options, context: context.with_crypto(System), on_ec2, current: Default::default() }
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
        let config = if self.on_ec2 { config.with_imds(IMDSv2RegionProvider::new()) } else { config };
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
        Ok(current.insert(self.find_credential().await?).clone())
    }

    async fn find_credential(&self) -> Result<Option<Credential>> {
        let in_variables = self.context.env_var("AWS_ACCESS_KEY_ID").is_some();
        if !in_variables && SharedConfig::new().load(&self.context).await?.get("login_session").is_some() {
            // `reqsign` doesn't know credentials from `aws login`, but whoever has them also has the tool.
            let tool = ProcessCredentialProvider::new().with_command("aws configure export-credentials --format process");
            return tool.provide_credential(&self.context).await;
        }
        let provider = DefaultCredentialProvider::builder();
        let provider = if self.on_ec2 { provider } else { provider.no_imds() };
        provider.build().provide_credential(&self.context).await
    }
}

/// Elsewhere, nobody answers at the address for an instance's settings, and it would take a while to notice.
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
            Ok::<_, io::Error>(Response::from_parts(head, connection.body(length, SMALL_BODY).await?.into()))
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

#[cfg(test)]
mod tests {
    use super::*;
    use reqsign_core::StaticEnv;

    const CONFIG: &str = "
[default]
region = somewhere
endpoint_url = http://default
[profile keys]
region = there
[profile process]
credential_process = cat DIRECTORY/process
";

    const PROCESS: &str = r#"{"Version": 1, "AccessKeyId": "from-process", "SecretAccessKey": "secret"}"#;

    const CREDENTIALS: &str = "
[keys]
aws_access_key_id = from-file
aws_secret_access_key = secret
";

    /// An account in an environment that has these files and variables.
    fn account(variables: &[(&str, &str)], options: S3Options) -> Account {
        let test = std::thread::current().id();
        let directory = std::env::temp_dir().join(format!("account-test-{}-{test:?}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let file = |name: &str, text: &str| {
            let path = directory.join(name);
            std::fs::write(&path, text.replace("DIRECTORY", &directory.display().to_string())).unwrap();
            path.display().to_string()
        };
        file("process", PROCESS);
        let files = [("AWS_CONFIG_FILE", file("config", CONFIG)), ("AWS_SHARED_CREDENTIALS_FILE", file("credentials", CREDENTIALS))];
        let variables = variables.iter().map(|(name, value)| (*name, value.to_string())).chain(files);
        let envs = variables.map(|(name, value)| (name.to_string(), value)).collect();
        Account::with_env(options, StaticEnv { home_dir: None, envs }, false)
    }

    /// Whose credentials are used, the region and the endpoint.
    fn settings(variables: &[(&str, &str)], options: S3Options) -> (Option<String>, String, Option<String>) {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            let account = account(variables, options);
            let mut request = Request::get("https://bucket.s3.amazonaws.com/key?a=b").body(()).unwrap().into_parts().0;
            let region = account.region().await.unwrap();
            let signed = account.sign(&mut request, &region).await.unwrap();
            let header = request.headers.get("authorization").map(|header| header.to_str().unwrap());
            assert_eq!(signed, header.is_some());
            let id = header.map(|header| {
                let scope = header.split_once("Credential=").unwrap().1.split(',').next().unwrap();
                let [id, _, signed_region, "s3", "aws4_request"] = scope.split('/').collect::<Vec<_>>()[..] else { panic!("{header}") };
                assert_eq!(signed_region, region);
                id.to_string()
            });
            (id, region, account.endpoint().await.unwrap())
        })
    }

    #[test]
    fn settings_from_the_environment() {
        let expected = |id: Option<&str>, region: &str, endpoint: Option<&str>| (id.map(String::from), region.to_string(), endpoint.map(String::from));
        let find = |variables: &[(&str, &str)]| settings(variables, S3Options::default());
        assert_eq!(find(&[]), expected(None, "somewhere", Some("http://default")));
        assert_eq!(find(&[("AWS_PROFILE", "keys")]), expected(Some("from-file"), "there", None));
        assert_eq!(find(&[("AWS_PROFILE", "process")]), expected(Some("from-process"), "us-east-1", None));
        let keys = [("AWS_ACCESS_KEY_ID", "from-env"), ("AWS_SECRET_ACCESS_KEY", "secret"), ("AWS_REGION", "here")];
        assert_eq!(find(&keys), expected(Some("from-env"), "here", Some("http://default")));
        assert_eq!(find(&[("AWS_ENDPOINT_URL_S3", "http://s3")]).2.unwrap(), "http://s3");
        // Options win.
        let options = S3Options { endpoint: Some("http://mine".into()), region: Some("mine".into()), sign: false, ..Default::default() };
        assert_eq!(settings(&keys, options), expected(None, "mine", Some("http://mine")));
    }

    /// Searching takes much longer than a request.
    #[test]
    fn credentials_are_only_searched_once() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            for (profile, id) in [("default", None), ("keys", Some("from-file"))] {
                let account = account(&[("AWS_PROFILE", profile)], S3Options::default());
                let file = account.context.env_var("AWS_SHARED_CREDENTIALS_FILE").unwrap();
                for _ in 0..2 {
                    let credential = account.credential().await.unwrap();
                    assert_eq!(credential.as_ref().map(|c| &c.access_key_id[..]), id);
                    let others = format!("[{profile}]\naws_access_key_id = other\naws_secret_access_key = other\n");
                    std::fs::write(&file, others).unwrap();
                }
            }
        });
    }
}
