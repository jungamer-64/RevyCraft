use super::*;

#[tokio::test]
async fn packaged_1_18_2_storage_profile_boots() -> Result<(), RuntimeError> {
    let temp_dir = tempdir()?;
    let dist_dir = temp_dir.path().join("runtime").join("plugins");
    let mut config = loopback_server_config(temp_dir.path().join("world"));
    config.bootstrap.plugins_dir = dist_dir.clone();
    config.bootstrap.storage_profile = JE_1_18_2_STORAGE_PROFILE_ID.into();
    config.plugins.allowlist = Some(plugin_allowlist_with_supporting_plugins(
        &[JE_5_ADAPTER_ID],
        STORAGE_1_18_2_AND_AUTH_PLUGIN_IDS,
    ));
    seed_runtime_plugins(
        &dist_dir,
        &[JE_5_ADAPTER_ID],
        STORAGE_1_18_2_AND_AUTH_PLUGIN_IDS,
    )?;

    let server =
        build_test_server(config.clone(), plugin_test_registries_from_config(&config)?).await?;

    assert!(
        loaded_plugins_snapshot(&server)
            .await
            .resolve_storage_profile(JE_1_18_2_STORAGE_PROFILE_ID)
            .is_some()
    );
    server.shutdown().await
}

#[tokio::test]
async fn packaged_26_1_storage_profile_boots() -> Result<(), RuntimeError> {
    let temp_dir = tempdir()?;
    let dist_dir = temp_dir.path().join("runtime").join("plugins");
    let mut config = loopback_server_config(temp_dir.path().join("world"));
    config.bootstrap.plugins_dir = dist_dir.clone();
    config.bootstrap.storage_profile = JE_26_1_STORAGE_PROFILE_ID.into();
    config.plugins.allowlist = Some(plugin_allowlist_with_supporting_plugins(
        &[JE_5_ADAPTER_ID],
        STORAGE_26_1_AND_AUTH_PLUGIN_IDS,
    ));
    seed_runtime_plugins(
        &dist_dir,
        &[JE_5_ADAPTER_ID],
        STORAGE_26_1_AND_AUTH_PLUGIN_IDS,
    )?;

    let server =
        build_test_server(config.clone(), plugin_test_registries_from_config(&config)?).await?;

    assert!(
        loaded_plugins_snapshot(&server)
            .await
            .resolve_storage_profile(JE_26_1_STORAGE_PROFILE_ID)
            .is_some()
    );
    server.shutdown().await
}

#[tokio::test]
async fn storage_skip_keeps_dirty_state_after_runtime_save_failure() -> Result<(), RuntimeError> {
    let temp_dir = tempdir()?;
    let mut config = loopback_server_config(temp_dir.path().join("world"));
    config.bootstrap.storage_profile = FAILING_STORAGE_PROFILE_ID.into();
    config.plugins.failure_policy.storage = PluginFailureAction::Skip;
    let server = build_reloadable_test_server(
        config,
        packaged_failing_storage_registries(PluginFailureAction::Skip)?,
    )
    .await?;

    server.reload_runtime_core().await?;
    server.runtime.maybe_save().await?;
    assert!(server.runtime.authority.active().core.dirty().await);

    server.shutdown().await
}

#[tokio::test]
async fn plain_server_builder_rejects_reload_watch_without_reload_host() -> Result<(), RuntimeError>
{
    let temp_dir = tempdir()?;
    let mut config = loopback_server_config(temp_dir.path().join("world"));
    config.bootstrap.storage_profile = FAILING_STORAGE_PROFILE_ID.into();
    config.plugins.reload_watch = true;
    let LoadedPluginTestEnvironment { loaded_plugins, .. } =
        packaged_failing_storage_registries(PluginFailureAction::Skip)?;
    let source = ServerConfigSource::Inline(config.clone());
    let error =
        match boot_server(source, config.validate_owned()?, loaded_plugins, None, None).await {
            Ok(_) => panic!("plain server builder should reject reload watch settings"),
            Err(error) => error,
        };
    assert!(matches!(
        error,
        RuntimeError::Config(message)
            if message.contains("plugins.reload_watch requires a reload-capable supervisor boot")
    ));
    Ok(())
}

#[tokio::test]
async fn reloadable_server_builder_applies_reload_host_failure_policy() -> Result<(), RuntimeError>
{
    let temp_dir = tempdir()?;
    let mut config = loopback_server_config(temp_dir.path().join("world"));
    config.bootstrap.storage_profile = FAILING_STORAGE_PROFILE_ID.into();
    config.plugins.failure_policy.storage = PluginFailureAction::Skip;
    let LoadedPluginTestEnvironment { loaded_plugins, .. } =
        packaged_failing_storage_registries(PluginFailureAction::Skip)?;
    let LoadedPluginTestEnvironment {
        plugin_host: Some(reload_host),
        ..
    } = packaged_failing_storage_registries(PluginFailureAction::FailFast)?
    else {
        panic!("failing storage registries should include a plugin host");
    };
    let source = ServerConfigSource::Inline(config.clone());
    let server = boot_server(
        source,
        config.validate_owned()?,
        loaded_plugins,
        Some(reload_host),
        None,
    )
    .await?;

    server.reload_runtime_core().await?;
    let error = server
        .runtime
        .maybe_save()
        .await
        .expect_err("reload host should apply fail-fast failure policy");
    assert!(
        matches!(error, RuntimeError::PluginFatal(message) if message.contains("failed during runtime"))
    );

    let shutdown_error = server
        .shutdown()
        .await
        .expect_err("fail-fast runtime should surface plugin fatal during shutdown");
    assert!(
        matches!(shutdown_error, RuntimeError::PluginFatal(message) if message.contains("failed during runtime"))
    );
    Ok(())
}

#[tokio::test]
async fn storage_fail_fast_returns_plugin_fatal_on_runtime_save_failure() -> Result<(), RuntimeError>
{
    let temp_dir = tempdir()?;
    let mut config = loopback_server_config(temp_dir.path().join("world"));
    config.bootstrap.storage_profile = FAILING_STORAGE_PROFILE_ID.into();
    config.plugins.failure_policy.storage = PluginFailureAction::FailFast;
    let server = build_reloadable_test_server(
        config,
        packaged_failing_storage_registries(PluginFailureAction::FailFast)?,
    )
    .await?;

    server.reload_runtime_core().await?;
    let error = server
        .runtime
        .maybe_save()
        .await
        .expect_err("fail-fast storage policy should return a fatal runtime error");
    assert!(matches!(
        error,
        RuntimeError::PluginFatal(message) if message.contains("storage plugin")
    ));
    let shutdown_error = server
        .shutdown()
        .await
        .expect_err("dirty fail-fast storage should remain observable during shutdown");
    assert!(matches!(shutdown_error, RuntimeError::PluginFatal(_)));
    Ok(())
}
