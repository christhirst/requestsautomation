use std::{env, net::SocketAddr};

use requestsautomation::{
    config::Settings,
    error::CliError,
    grpcserver::{
        self,
        proto::{self, user_server::UserServer},
    },
};
use tonic::transport::Server;
use tracing::info;

async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(e) = tokio::signal::ctrl_c().await {
            tracing::error!("Failed to install Ctrl+C handler: {e}");
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(e) => {
                tracing::error!("Failed to install SIGTERM handler: {e}");
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }

    info!("Shutdown signal received, stopping gRPC server");
}

#[tokio::main]
async fn main() -> Result<(), CliError> {
    let conf = Settings::new()?;

    let env_loglevel = env::var("LOGLEVEL").unwrap_or_else(|_| conf.loglevel.clone());
    let loglevel = env_loglevel
        .parse::<tracing::Level>()
        .unwrap_or(tracing::Level::INFO);

    let subscriber = tracing_subscriber::fmt().with_max_level(loglevel).finish();
    tracing::subscriber::set_global_default(subscriber)?;

    let geturl = format!(
        "{}{}{}",
        conf.grpc.baseurl,
        conf.grpc.urlput,
        conf.grpc.urlget.as_deref().unwrap_or_default()
    );

    info!(
        "Version: {:?}, LOGLEVEL: {:?}, OIM Endpoint: {:?}",
        env!("CARGO_PKG_VERSION"),
        env_loglevel,
        geturl
    );

    let addr: SocketAddr =
        format!("{}:{}", conf.grpc_server.host, conf.grpc_server.port).parse()?;

    info!("Initializing gRPC UserService");
    let user_service = grpcserver::UserService::new(conf).await?;

    info!("Configuring gRPC server reflection");
    let reflection_service = tonic_reflection::server::Builder::configure()
        .register_encoded_file_descriptor_set(proto::FILE_DESCRIPTOR_SET)
        .build_v1()?;

    info!("gRPC server listening on {addr}");
    Server::builder()
        .accept_http1(true)
        .add_service(reflection_service)
        .add_service(UserServer::new(user_service))
        .serve_with_shutdown(addr, shutdown_signal())
        .await?;

    Ok(())
}
