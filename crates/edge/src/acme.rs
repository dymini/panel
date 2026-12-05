use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use instant_acme::{
    Account, AuthorizationStatus, ChallengeType, Identifier, LetsEncrypt, NewAccount, NewOrder,
    OrderStatus, RetryPolicy,
};
use tokio::sync::watch;

use crate::proxy::Proxy;

pub const CHALLENGE_PREFIX: &str = "/.well-known/acme-challenge/";
const RENEW_BEFORE: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const FAILED_RETRY: Duration = Duration::from_secs(15 * 60);

pub struct Challenge {
    pub host: String,
    pub token: String,
    pub value: String,
}

pub async fn maintain(
    proxy: Arc<Proxy>,
    directory: PathBuf,
    email: Option<String>,
    revision: watch::Sender<()>,
) {
    let mut account = None;
    let mut failures = HashMap::new();
    let mut interval = tokio::time::interval(Duration::from_secs(30));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        let renew_at = unix_now().saturating_add(RENEW_BEFORE.as_secs()) as i64;
        let hosts: Vec<_> = proxy
            .routes
            .load()
            .acme_hosts
            .iter()
            .filter(|(host, expiry)| {
                expiry.is_none_or(|expiry| expiry <= renew_at)
                    && failures
                        .get(*host)
                        .is_none_or(|retry| Instant::now() >= *retry)
            })
            .map(|(host, _)| host.clone())
            .collect();
        if hosts.is_empty() {
            continue;
        }
        if account.is_none() {
            match tokio::time::timeout(
                Duration::from_secs(30),
                load_account(&directory, email.as_deref()),
            )
            .await
            {
                Ok(Ok(loaded)) => account = Some(loaded),
                Ok(Err(error)) => {
                    tracing::warn!(%error, "Edge ACME account unavailable");
                    tokio::time::sleep(FAILED_RETRY).await;
                    continue;
                }
                Err(_) => {
                    tracing::warn!("Edge ACME account connection timed out");
                    tokio::time::sleep(FAILED_RETRY).await;
                    continue;
                }
            }
        }
        for host in hosts {
            if !proxy.routes.load().acme_hosts.contains_key(&host) {
                continue;
            }
            let result = tokio::time::timeout(
                Duration::from_secs(180),
                issue(account.as_ref().expect("ACME account"), &proxy, &host),
            )
            .await
            .context("certificate order timed out")
            .and_then(|result| result)
            .and_then(|pem| write_secret(&directory, &format!("{host}.pem"), pem.as_bytes()));
            match result {
                Ok(()) => {
                    failures.remove(&host);
                    let _ = revision.send(());
                    tracing::info!(%host, "Edge ACME certificate stored");
                }
                Err(error) => {
                    failures.insert(host.clone(), Instant::now() + FAILED_RETRY);
                    tracing::warn!(%host, %error, "Edge ACME certificate renewal failed");
                }
            }
        }
        failures.retain(|host, _| proxy.routes.load().acme_hosts.contains_key(host));
    }
}

async fn load_account(directory: &Path, email: Option<&str>) -> Result<Account> {
    std::fs::create_dir_all(directory).context("create Edge ACME state directory")?;
    let builder = Account::builder()?;
    match std::fs::read(directory.join("account.json")) {
        Ok(bytes) => Ok(builder
            .from_credentials(serde_json::from_slice(&bytes)?)
            .await?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let contact: Vec<_> = email
                .map(|email| format!("mailto:{email}"))
                .into_iter()
                .collect();
            let contact: Vec<_> = contact.iter().map(String::as_str).collect();
            let (account, credentials) = builder
                .create(
                    &NewAccount {
                        contact: &contact,
                        terms_of_service_agreed: true,
                        only_return_existing: false,
                    },
                    LetsEncrypt::Production.url().to_owned(),
                    None,
                )
                .await?;
            write_secret(
                directory,
                "account.json",
                &serde_json::to_vec(&credentials)?,
            )?;
            Ok(account)
        }
        Err(error) => Err(error).context("read Edge ACME account"),
    }
}

async fn issue(account: &Account, proxy: &Proxy, host: &str) -> Result<String> {
    let identifiers = [Identifier::Dns(host.to_owned())];
    let mut order = account.new_order(&NewOrder::new(&identifiers)).await?;
    let _challenge = ChallengeLease(proxy);
    let mut authorizations = order.authorizations();
    while let Some(result) = authorizations.next().await {
        let mut authorization = result?;
        match authorization.status {
            AuthorizationStatus::Valid => continue,
            AuthorizationStatus::Pending => {}
            status => anyhow::bail!("ACME authorization is {status:?}"),
        }
        let mut challenge = authorization
            .challenge(ChallengeType::Http01)
            .context("ACME server did not offer HTTP-01")?;
        proxy.challenge.store(Some(Arc::new(Challenge {
            host: host.to_owned(),
            token: challenge.token.clone(),
            value: challenge.key_authorization().as_str().to_owned(),
        })));
        challenge.set_ready().await?;
    }
    let policy = RetryPolicy::default();
    let status = order.poll_ready(&policy).await?;
    anyhow::ensure!(status == OrderStatus::Ready, "ACME order is {status:?}");
    let key = order.finalize().await?;
    let chain = order.poll_certificate(&policy).await?;
    Ok(format!("{chain}\n{key}"))
}

struct ChallengeLease<'a>(&'a Proxy);

impl Drop for ChallengeLease<'_> {
    fn drop(&mut self) {
        self.0.challenge.store(None);
    }
}

fn write_secret(directory: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(directory.join(name))?;
    Ok(())
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
