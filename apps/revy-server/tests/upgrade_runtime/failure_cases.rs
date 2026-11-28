use crate::common::{
    PreparedServer, expect_upgrade_error, fetch_status, kill_server, upgrade_test_lock,
};
use crate::support::TestResult;
use std::time::Duration;
use tonic::Code;

#[tokio::test]
async fn grpc_upgrade_invalid_executable_path_preserves_active_runtime() -> TestResult<()> {
    let _guard = upgrade_test_lock().lock().await;
    let server = PreparedServer::remote_admin("grpc-upgrade-invalid-executable")?;
    let (mut child, _logs) = server.spawn_logged("grpc-upgrade-invalid-executable")?;
    let mut client = server.wait_for_client(Duration::from_secs(5)).await?;

    expect_upgrade_error(
        &mut client,
        &server.missing_bootstrap_path(),
        Code::FailedPrecondition,
        "upgrade should reject a missing executable before staging",
    )
    .await?;
    let status = fetch_status(&mut client).await?;
    assert!(status.upgrade.is_none());

    kill_server(&mut child)
}

#[tokio::test]
async fn child_exit_before_hello_releases_the_upgrade() -> TestResult<()> {
    let _guard = upgrade_test_lock().lock().await;
    let server = PreparedServer::remote_admin("grpc-upgrade-child-exits-before-hello")?;
    let (mut parent, _logs) = server.spawn_logged("grpc-upgrade-child-exits-before-hello")?;
    let result = async {
        let mut client = server.wait_for_client(Duration::from_secs(5)).await?;
        // The Rust test executable rejects the transfer argument and exits without a Hello.
        let non_candidate = std::env::current_exe()?;
        tokio::time::timeout(
            Duration::from_secs(5),
            expect_upgrade_error(
                &mut client,
                non_candidate
                    .to_str()
                    .ok_or("non-UTF-8 test executable path")?,
                Code::FailedPrecondition,
                "early child exit should abort the upgrade",
            ),
        )
        .await??;
        assert!(fetch_status(&mut client).await?.upgrade.is_none());
        Ok(())
    }
    .await;
    kill_server(&mut parent)?;
    result
}
