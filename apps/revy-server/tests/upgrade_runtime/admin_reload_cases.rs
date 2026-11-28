use crate::common::{
    PreparedServer, authorized_request, fetch_status, kill_server, reload_runtime,
    upgrade_test_lock, wait_for_grpc_client,
};
use crate::support::TestResult;
use mc_plugin_admin_grpc::admin::{ReloadRuntimeRequest, RuntimeReloadMode};
use std::fs;
use std::net::{SocketAddr, TcpListener};
use std::time::Duration;

const READY_TIMEOUT: Duration = Duration::from_secs(8);

#[tokio::test]
async fn full_reload_rejects_unavailable_admin_listener_before_publication() -> TestResult<()> {
    let _guard = upgrade_test_lock().lock().await;
    let server = PreparedServer::remote_admin("admin-reload-original")?;
    let occupied = TcpListener::bind(("127.0.0.1", 0))?;
    let (mut parent, _logs) = server.spawn_logged("admin-reload-occupied-port")?;
    let result = async {
        let mut client = server.wait_for_client(READY_TIMEOUT).await?;
        let previous = fetch_status(&mut client).await?;
        replace_admin_config(
            &server,
            occupied.local_addr()?,
            "admin-reload-candidate",
            false,
        )?;

        let error = tokio::time::timeout(
            READY_TIMEOUT,
            client.reload_runtime(authorized_request(ReloadRuntimeRequest {
                mode: RuntimeReloadMode::Full as i32,
            })),
        )
        .await?
        .expect_err("occupied admin listener must abort the full reload");
        assert!(
            error
                .message()
                .contains("failed to bind admin TCP listener")
        );
        let current = fetch_status(&mut client).await?;
        assert_eq!(current.motd, previous.motd);
        assert_eq!(current.last_cutover, previous.last_cutover);

        // Changing the surface config path can reuse the live socket at the same address.
        replace_admin_config(&server, server.grpc_addr, "admin-reload-reused", false)?;
        reload_runtime(&mut client, RuntimeReloadMode::Full).await?;
        let mut next = wait_for_grpc_client(server.grpc_addr, READY_TIMEOUT).await?;
        assert_eq!(fetch_status(&mut next).await?.motd, "admin-reload-reused");
        Ok(())
    }
    .await;
    if parent.try_wait()?.is_none() {
        kill_server(&mut parent)?;
    }
    result
}

#[tokio::test]
async fn watch_reload_moves_admin_listener_with_the_runtime_epoch() -> TestResult<()> {
    let _guard = upgrade_test_lock().lock().await;
    let server = PreparedServer::remote_admin("admin-reload-original")?;
    let (mut parent, _logs) = server.spawn_logged("admin-reload-watch")?;
    let result = async {
        let mut client = server.wait_for_client(READY_TIMEOUT).await?;
        let _ = fetch_status(&mut client).await?;
        let reservation = TcpListener::bind(("127.0.0.1", 0))?;
        let target = reservation.local_addr()?;
        drop(reservation);
        replace_admin_config(&server, target, "admin-watch-candidate", true)?;
        let mut next = tokio::time::timeout(READY_TIMEOUT, async {
            loop {
                if let Ok(client) = crate::common::grpc_client(target).await {
                    return client;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await?;
        assert_eq!(fetch_status(&mut next).await?.motd, "admin-watch-candidate");
        crate::common::wait_for_tcp_closed(server.grpc_addr, READY_TIMEOUT)?;
        Ok(())
    }
    .await;
    if parent.try_wait()?.is_none() {
        kill_server(&mut parent)?;
    }
    result
}

fn replace_admin_config(
    server: &PreparedServer,
    address: SocketAddr,
    motd: &str,
    watch: bool,
) -> TestResult<()> {
    let runtime = server.temp_path().join("runtime");
    let grpc_file = runtime.join("admin-grpc.toml");
    fs::write(
        runtime.join("admin-grpc-next.toml"),
        fs::read_to_string(grpc_file)?.replace(&server.grpc_addr.to_string(), &address.to_string()),
    )?;
    let server_file = runtime.join("server.toml");
    let config = fs::read_to_string(&server_file)?
        .replace("admin-grpc.toml", "admin-grpc-next.toml")
        .replace("admin-reload-original", motd);
    let config = if watch {
        config.replacen("reload_watch = false", "reload_watch = true", 1)
    } else {
        config
    };
    fs::write(server_file, config)?;
    Ok(())
}
