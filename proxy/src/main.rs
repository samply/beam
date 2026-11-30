#![allow(unused_imports)]

use std::future::Future;
use std::time::Duration;

use axum::http::{header, HeaderValue, StatusCode};
use beam_lib::AppOrProxyId;
use clap::Parser;
use futures::future::Ready;
use futures::StreamExt;
use shared::crypto::CryptoPublicPortion;
use shared::errors::SamplyBeamError;
use shared::http_client::{self, SamplyHttpClient};
use shared::{reqwest, EncryptedMessage, MsgEmpty, PlainMessage};
use sse_stream::SseStream;
use tokio::time::Instant;
use tracing::{debug, error, info, warn};
use tryhard::{backoff_strategies::ExponentialBackoff, RetryFuture, RetryFutureConfig};

use crate::config::{CliArgs, Config};
use crate::crypto::GetCertsFromBroker;
use crate::serve_tasks::{sign_request, sse_error_is_timeout};

mod auth;
mod banner;
mod config;
mod crypto;
mod serve;
mod serve_health;
#[cfg(feature = "sockets")]
mod serve_sockets;
mod serve_tasks;

pub(crate) const PROXY_TIMEOUT: u64 = 120;

#[tokio::main]
pub async fn main() -> anyhow::Result<()> {
    let args = CliArgs::parse();
    let _log_guard = shared::logger::init_logger(&args.log_options)?;
    banner::print_banner();

    let config = Config::load(args)?;
    let retry_policy = reqwest::retry::for_host(config.broker_uri.host_str().unwrap().to_string())
        .classify_fn(|res| {
            if res.method() != reqwest::Method::GET {
                return res.success();
            }
            if let Some(
                StatusCode::BAD_GATEWAY
                | StatusCode::SERVICE_UNAVAILABLE
                | StatusCode::GATEWAY_TIMEOUT,
            ) = res.status()
            {
                res.retryable()
            } else if res
                .error()
                .and_then(|e| e.downcast_ref::<reqwest::Error>())
                .is_some_and(reqwest::Error::is_timeout)
            {
                res.retryable()
            } else {
                res.success()
            }
        })
        .max_extra_load(2.0)
        .max_retries_per_request(3);
    let client = http_client::builder(
        &config.tls_ca_certificates,
        Some(Duration::from_secs(PROXY_TIMEOUT)),
        Some(Duration::from_secs(20)),
    )
    .retry(retry_policy)
    .build()?;
    let config = tokio::select! {
        config = setup_config_and_pki(config, &client) => {
            config?
        },
        () = shared::graceful_shutdown::wait_for_signal() => {
            std::process::exit(1);
        }
    };
    spawn_controller_polling(client.clone(), config);

    serve::serve(config, client).await?;
    Ok(())
}

async fn setup_config_and_pki(
    prelim_config: Config,
    client: &SamplyHttpClient,
) -> Result<&'static Config, SamplyBeamError> {
    if let Err(err) = retry_notify(
        || get_broker_health(&prelim_config, &client),
        |err, dur| {
            warn!(
                "Still trying to reach Broker: {err}. Retrying in {}s",
                dur.as_secs()
            );
        },
    )
    .await
    {
        error!("Giving up reaching Broker: {err}");
        std::process::exit(1);
    } else {
        info!("Connected to Broker: {}", &prelim_config.broker_uri);
    }

    shared::crypto::init_cert_getter(GetCertsFromBroker::new(
        client.clone(),
        prelim_config.clone(),
    ));
    let result = retry_notify(
        || init_crypto(&prelim_config),
        |err, dur| {
            warn!(
                "Still trying to initialize certificate chain: {err}. Retrying in {}s",
                dur.as_secs()
            );
        },
    )
    .await;
    let config = match result {
        Err(err) => {
            error!("Giving up on initializing certificate chain: {}", err);
            std::process::exit(1);
        }
        Ok(crypto_config) => {
            debug!("Certificate chain successfully initialized and validated");
            Box::leak(Box::new(Config {
                crypto: crypto_config,
                ..prelim_config
            }))
        }
    };
    Ok(config)
}

fn retry_notify<F, T, Fut, E, Cb>(
    f: F,
    on_error: Cb,
) -> RetryFuture<F, Fut, ExponentialBackoff, Box<dyn Fn(u32, Option<Duration>, &E) -> Ready<()>>>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, E>>,
    Cb: Fn(&E, Duration) + 'static,
{
    tryhard::retry_fn(f)
        .retries(100)
        .exponential_backoff(Duration::from_secs(1))
        .max_delay(Duration::from_secs(120))
        .on_retry(Box::new(move |_, b, e| {
            futures::future::ready(on_error(e, b.unwrap_or(Duration::MAX)))
        }))
}

async fn init_crypto(config: &Config) -> Result<config::ConfigCrypto, SamplyBeamError> {
    shared::crypto::init_ca_chain(config.rootcert).await?;

    let _public_info: Vec<_> =
        shared::crypto::get_all_certs_and_clients_by_cname_as_pemstr(&config.proxy_id)
            .await
            .into_iter()
            .filter_map(|r| {
                r.map_err(|e| debug!("Unable to fetch certificate: {e}"))
                    .ok()
            })
            .collect();
    let (public_info, new_crpto) = crate::crypto::load_public_crypto_for_proxy(&config).await?;
    let common_name = public_info
        .cert
        .common_names()
        .next()
        .ok_or(shared::errors::CertificateInvalidReason::NoCommonName)?;
    if &common_name != config.proxy_id.as_ref() {
        return Err(SamplyBeamError::ConfigurationFailed(format!("Unable to retrieve a certificate matching your Proxy ID. Expected {common_name}, got {}. Please check your configuration", config.proxy_id.as_ref())));
    }

    info!(
        "Certificate retrieved for our proxy ID {common_name} (serial {})",
        public_info.cert.serial_number()
    );

    Ok(new_crpto)
}

async fn get_broker_health(
    config: &Config,
    client: &SamplyHttpClient,
) -> Result<(), SamplyBeamError> {
    let uri = config
        .broker_uri
        .join("/v1/health")
        .expect("Uri to be constructed correctly");
    let resp = client
        .get(uri.clone())
        .header(
            header::USER_AGENT,
            HeaderValue::from_static(env!("SAMPLY_USER_AGENT")),
        )
        .send()
        .await?;

    match resp.status() {
        StatusCode::OK => Ok(()),
        _ => Err(SamplyBeamError::InternalSynchronizationError(format!(
            "Unexpected reply from Broker, received status code {}",
            resp.status()
        ))),
    }
}

fn spawn_controller_polling(client: SamplyHttpClient, config: &'static Config) {
    const RETRY_INTERVAL: Duration = Duration::from_secs(60);
    tokio::spawn(async move {
        let mut retries_this_min = 0;
        let mut reset_interval = Instant::now() + RETRY_INTERVAL;
        loop {
            if reset_interval < Instant::now() {
                retries_this_min = 0;
                reset_interval = Instant::now() + RETRY_INTERVAL;
            }
            let body = EncryptedMessage::MsgEmpty(MsgEmpty {
                from: AppOrProxyId::Proxy(config.proxy_id.clone()),
            });
            let (parts, body) =
                axum::http::Request::get(format!("{}v1/control", config.broker_uri))
                    .header(header::USER_AGENT, env!("SAMPLY_USER_AGENT"))
                    .body(body)
                    .expect("To build request successfully")
                    .into_parts();

            let req = sign_request(body, parts, &config)
                .await
                .expect("Unable to sign request; this should always work");
            // In the future this will poll actual control related tasks
            let res = match client.execute(req).await {
                Ok(res) if res.status() == StatusCode::CONFLICT => {
                    error!("A beam proxy with the same id is already running!");
                    std::process::exit(409);
                }
                Ok(res) if res.status() != StatusCode::OK => {
                    if retries_this_min < 10 {
                        retries_this_min += 1;
                        debug!(
                            "Unexpected status code getting control tasks from broker: {}",
                            res.status()
                        );
                    } else {
                        warn!(
                            "Retried more then 10 times in one minute getting status code: {}",
                            res.status()
                        );
                        tokio::time::sleep(RETRY_INTERVAL).await;
                    }
                    continue;
                }
                Ok(res) => res,
                Err(e) => {
                    warn!(
                        "Error getting control tasks from broker; retrying in {}s: {e}",
                        RETRY_INTERVAL.as_secs()
                    );
                    tokio::time::sleep(RETRY_INTERVAL).await;
                    continue;
                }
            };
            let mut reader = SseStream::from_bytes_stream(res.bytes_stream());
            while let Some(ev) = reader.next().await {
                match ev {
                    Ok(_) => (),
                    Err(e) if sse_error_is_timeout(&e) => {
                        debug!("SSE connection timed out");
                        break;
                    }
                    Err(err) => {
                        error!("Got error reading SSE stream: {err}");
                        break;
                    }
                };
            }
        }
    });
}
