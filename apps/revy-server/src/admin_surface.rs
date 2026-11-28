use crate::process_surfaces::{
    HandoffResource, PausedAdminSurfaceInstance, PausedAdminSurfaceResource,
};
use mc_plugin_abi::host::AdminSurfaceHostApiV9;
use mc_plugin_abi::raw::{ByteSlice, OwnedBuffer, PluginStatus, Utf8Slice};
use mc_plugin_contract::codec::admin as plugin_admin;
use mc_plugin_contract::codec::admin_surface::{AdminSurfaceResource, TCP_LISTENER_RESOURCE};
use revy_server_runtime::RuntimeError;
use revy_server_runtime::runtime::{
    AdminControlPlaneHandle, AdminSurfaceReloadRequest, AdminSurfaceSelection, ServerSupervisor,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::c_void;
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

#[cfg(unix)]
use std::os::fd::RawFd;

#[cfg(windows)]
use std::os::windows::io::{AsRawHandle, RawHandle};

#[cfg(windows)]
use windows_sys::Win32::{
    Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE, INVALID_HANDLE_VALUE},
    System::Threading::GetCurrentProcess,
};

pub(crate) struct AdminSurfaceSupervisor {
    server: Arc<ServerSupervisor>,
    shared_context: Arc<SharedAdminSurfaceHostContext>,
    state: SupervisorState,
    retiring: tokio::task::JoinSet<Result<(), RuntimeError>>,
}

enum SupervisorState {
    Inactive,
    Active(HashMap<String, TrackedSurface>),
    Paused(HashMap<String, TrackedSurface>),
}

struct TrackedSurface {
    instance_id: String,
    surface_config_path: Option<PathBuf>,
    profile: Arc<dyn mc_plugin_host::runtime::AdminSurfaceProfileHandle>,
    profile_id: String,
    host_context: Arc<InstanceAdminSurfaceHostContext>,
}

struct SharedAdminSurfaceHostContext {
    control_plane: AdminControlPlaneHandle,
    runtime_handle: tokio::runtime::Handle,
}

struct InstanceAdminSurfaceHostContext {
    shared: Arc<SharedAdminSurfaceHostContext>,
    unclaimed_resources: Mutex<HashSet<String>>,
    handoff_resources: Mutex<HashMap<String, HandoffResource>>,
    listener: Option<BoundAdminListener>,
}

struct BoundAdminListener {
    requested: SocketAddr,
    socket: TcpListener,
}

struct PreparedAdminSurfaces {
    desired_ids: HashSet<String>,
    additions: HashMap<String, TrackedSurface>,
}

impl AdminSurfaceSupervisor {
    pub(crate) fn new(
        server: Arc<ServerSupervisor>,
        control_plane: AdminControlPlaneHandle,
    ) -> Self {
        Self {
            server,
            shared_context: Arc::new(SharedAdminSurfaceHostContext {
                control_plane,
                runtime_handle: tokio::runtime::Handle::current(),
            }),
            state: SupervisorState::Inactive,
            retiring: tokio::task::JoinSet::new(),
        }
    }

    pub(crate) async fn start_initial(&mut self) -> Result<(), RuntimeError> {
        let desired = self.server.current_admin_surfaces().await;
        let prepared = self.prepare_surfaces(desired)?;
        self.publish_surfaces(prepared)
    }

    pub(crate) async fn reload(&mut self, request: AdminSurfaceReloadRequest) {
        let prepared = match self.prepare_surfaces(request.selections) {
            Ok(prepared) => prepared,
            Err(error) => {
                let _ = request.prepared.send(Err(error));
                return;
            }
        };
        if request.prepared.send(Ok(())).is_err() || request.publication.await.is_err() {
            self.retire(prepared.additions.into_values());
            return;
        }
        let applied = self.publish_surfaces(prepared);
        if let Err(Err(error)) = request.activated.send(applied) {
            eprintln!("published management surfaces failed to activate: {error}");
        }
    }

    fn prepare_surfaces(
        &mut self,
        desired: Vec<AdminSurfaceSelection>,
    ) -> Result<PreparedAdminSurfaces, RuntimeError> {
        let current = match &self.state {
            SupervisorState::Inactive => None,
            SupervisorState::Active(current) => Some(current),
            SupervisorState::Paused(_) => {
                return Err(RuntimeError::Config(
                    "admin surfaces are paused for executable upgrade".to_string(),
                ));
            }
        };
        let mut prepared = PreparedAdminSurfaces {
            desired_ids: HashSet::with_capacity(desired.len()),
            additions: HashMap::new(),
        };
        for selection in desired {
            prepared.desired_ids.insert(selection.instance_id.clone());
            let previous = current.and_then(|current| current.get(&selection.instance_id));
            if previous.is_some_and(|previous| same_surface(previous, &selection)) {
                continue;
            }
            match prepare_surface(&self.shared_context, selection, previous) {
                Ok(surface) => {
                    prepared
                        .additions
                        .insert(surface.instance_id.clone(), surface);
                }
                Err(error) => {
                    self.retire(prepared.additions.into_values());
                    return Err(error);
                }
            }
        }
        Ok(prepared)
    }

    fn publish_surfaces(&mut self, prepared: PreparedAdminSurfaces) -> Result<(), RuntimeError> {
        let PreparedAdminSurfaces {
            desired_ids,
            additions,
        } = prepared;
        let mut next = HashMap::with_capacity(desired_ids.len());
        let mut first_error = None;
        if let SupervisorState::Active(current) =
            std::mem::replace(&mut self.state, SupervisorState::Inactive)
        {
            for (id, surface) in current {
                if desired_ids.contains(&id) && !additions.contains_key(&id) {
                    next.insert(id, surface);
                } else {
                    if let Err(error) = surface.set_admission(false) {
                        first_error.get_or_insert(error);
                    }
                    self.retire(std::iter::once(surface));
                }
            }
        }
        for (id, surface) in additions {
            if let Err(error) = surface.set_admission(true) {
                first_error.get_or_insert(error);
            }
            next.insert(id, surface);
        }
        if !next.is_empty() {
            self.state = SupervisorState::Active(next);
        }
        first_error.map_or(Ok(()), Err)
    }

    fn retire(&mut self, surfaces: impl IntoIterator<Item = TrackedSurface>) {
        for surface in surfaces {
            // A retiring surface may still be writing the response to its own reload request.
            self.retiring
                .spawn_blocking(move || shutdown_surface(surface));
        }
    }

    pub(crate) fn has_retiring(&self) -> bool {
        !self.retiring.is_empty()
    }

    pub(crate) async fn observe_retirement(&mut self) -> Result<(), RuntimeError> {
        match self.retiring.join_next().await {
            Some(result) => result?,
            None => Ok(()),
        }
    }

    pub(crate) async fn pause_for_upgrade(
        &mut self,
    ) -> Result<Vec<PausedAdminSurfaceInstance>, RuntimeError> {
        let active = match &mut self.state {
            SupervisorState::Inactive => return Ok(Vec::new()),
            SupervisorState::Paused(_) => {
                return Err(RuntimeError::Config(
                    "admin surfaces are already paused for upgrade".to_string(),
                ));
            }
            SupervisorState::Active(active) => active,
        };

        let mut instance_ids = active.keys().collect::<Vec<_>>();
        instance_ids.sort();
        let mut paused_instances: Vec<PausedAdminSurfaceInstance> =
            Vec::with_capacity(instance_ids.len());
        for instance_id in instance_ids {
            let tracked = active
                .get(instance_id)
                .expect("tracked surface should exist while pausing");
            let pause = match tracked
                .profile
                .pause_for_upgrade(instance_id, tracked.host_context.host_api())
            {
                Ok(pause) => pause,
                Err(error) => {
                    for paused in paused_instances.drain(..) {
                        if let Some(surface) = active.get(&paused.instance_id)
                            && let Err(error) = surface.resume_after_upgrade_rollback(paused)
                        {
                            eprintln!("failed to roll back admin surface pause: {error}");
                        }
                    }
                    return Err(error.into());
                }
            };
            let handoff_resources = std::mem::take(
                &mut *tracked
                    .host_context
                    .handoff_resources
                    .lock()
                    .expect("admin surface handoff resources mutex should not be poisoned"),
            );
            paused_instances.push(PausedAdminSurfaceInstance {
                instance_id: instance_id.clone(),
                resume_payload: pause.resume_payload,
                handoff_resources: handoff_resources
                    .into_iter()
                    .map(|(name, resource)| PausedAdminSurfaceResource { name, resource })
                    .collect(),
            });
        }

        self.state = SupervisorState::Paused(std::mem::take(active));
        Ok(paused_instances)
    }

    pub(crate) async fn resume_from_upgrade(
        &mut self,
        paused_instances: Vec<PausedAdminSurfaceInstance>,
    ) -> Result<(), RuntimeError> {
        if !matches!(self.state, SupervisorState::Inactive) {
            return Err(RuntimeError::Config(
                "cannot resume admin surfaces while they are already active".to_string(),
            ));
        }

        let desired = self.server.current_admin_surfaces().await;
        let mut desired_by_instance = desired
            .into_iter()
            .map(|selection| (selection.instance_id.clone(), selection))
            .collect::<BTreeMap<_, _>>();
        let mut active = HashMap::new();
        let prepared = (|| {
            for paused in paused_instances {
                let Some(selection) = desired_by_instance.remove(&paused.instance_id) else {
                    return Err(RuntimeError::Config(format!(
                        "upgrade child did not have an active admin surface selection for `{}`",
                        paused.instance_id
                    )));
                };
                let surface = resume_surface(&self.shared_context, selection, paused)?;
                active.insert(surface.instance_id.clone(), surface);
            }
            for (_, selection) in desired_by_instance {
                let surface = prepare_surface(&self.shared_context, selection, None)?;
                active.insert(surface.instance_id.clone(), surface);
            }
            Ok(())
        })();
        if let Err(error) = prepared {
            self.retire(active.into_values());
            return Err(error);
        }

        self.state = if active.is_empty() {
            SupervisorState::Inactive
        } else {
            SupervisorState::Active(active)
        };
        Ok(())
    }

    pub(crate) fn activate_imported(&mut self) -> Result<(), RuntimeError> {
        let active = match &self.state {
            SupervisorState::Inactive => return Ok(()),
            SupervisorState::Paused(_) => {
                return Err(RuntimeError::Config(
                    "cannot activate admin surfaces while they are paused for upgrade".to_string(),
                ));
            }
            SupervisorState::Active(active) => active,
        };
        for tracked in active.values() {
            tracked.set_admission(true)?;
        }
        Ok(())
    }

    pub(crate) fn resume_after_upgrade_rollback(
        &mut self,
        paused_instances: Vec<PausedAdminSurfaceInstance>,
    ) -> Result<(), RuntimeError> {
        let paused = match std::mem::replace(&mut self.state, SupervisorState::Inactive) {
            SupervisorState::Inactive => return Ok(()),
            SupervisorState::Active(active) => {
                self.state = SupervisorState::Active(active);
                return Ok(());
            }
            SupervisorState::Paused(paused) => paused,
        };
        let mut first_error = None;
        for instance in paused_instances {
            if let Some(surface) = paused.get(&instance.instance_id)
                && let Err(error) = surface.resume_after_upgrade_rollback(instance)
            {
                first_error.get_or_insert(error);
            }
        }
        self.state = SupervisorState::Active(paused);
        first_error.map_or(Ok(()), Err)
    }

    pub(crate) async fn shutdown_current(&mut self) -> Result<(), RuntimeError> {
        match std::mem::replace(&mut self.state, SupervisorState::Inactive) {
            SupervisorState::Inactive => {}
            SupervisorState::Active(active) | SupervisorState::Paused(active) => {
                self.retire(active.into_values());
            }
        }
        let mut first_error = None;
        while self.has_retiring() {
            if let Err(error) = self.observe_retirement().await {
                first_error.get_or_insert(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }
}

impl TrackedSurface {
    fn resume_after_upgrade_rollback(
        &self,
        paused: PausedAdminSurfaceInstance,
    ) -> Result<(), RuntimeError> {
        self.host_context
            .set_handoff_resources(paused.handoff_resources);
        let result = self
            .profile
            .resume_after_upgrade_rollback(&self.instance_id, self.host_context.host_api());
        self.host_context.set_handoff_resources(Vec::new());
        result?;
        Ok(())
    }

    fn set_admission(&self, accepting: bool) -> Result<(), RuntimeError> {
        self.profile
            .set_admission(&self.instance_id, self.host_context.host_api(), accepting)?;
        Ok(())
    }
}

fn prepare_surface(
    shared: &Arc<SharedAdminSurfaceHostContext>,
    selection: AdminSurfaceSelection,
    previous: Option<&TrackedSurface>,
) -> Result<TrackedSurface, RuntimeError> {
    let listener = selection
        .tcp_listen_address
        .map(|requested| {
            let current = previous.and_then(|previous| previous.host_context.listener.as_ref());
            let socket =
                if let Some(current) = current.filter(|current| current.requested == requested) {
                    current.socket.try_clone()?
                } else {
                    TcpListener::bind(requested).map_err(|error| {
                        RuntimeError::Config(format!(
                            "failed to bind admin TCP listener on {requested}: {error}"
                        ))
                    })?
                };
            Ok::<_, RuntimeError>(BoundAdminListener { requested, socket })
        })
        .transpose()?;
    let surface = tracked_surface(shared, selection, listener);
    surface.profile.prepare(
        &surface.instance_id,
        surface.surface_config_path.as_deref(),
        surface.host_context.host_api(),
    )?;
    Ok(surface)
}

fn tracked_surface(
    shared: &Arc<SharedAdminSurfaceHostContext>,
    selection: AdminSurfaceSelection,
    listener: Option<BoundAdminListener>,
) -> TrackedSurface {
    let mut claims = selection
        .required_process_resources
        .into_iter()
        .collect::<HashSet<_>>();
    if listener.is_some() {
        claims.insert(TCP_LISTENER_RESOURCE.to_string());
    }
    let host_context = Arc::new(InstanceAdminSurfaceHostContext {
        shared: Arc::clone(shared),
        unclaimed_resources: Mutex::new(claims),
        handoff_resources: Mutex::new(HashMap::new()),
        listener,
    });
    TrackedSurface {
        instance_id: selection.instance_id,
        surface_config_path: selection.surface_config_path,
        profile_id: selection.profile.profile_id().as_str().to_string(),
        profile: selection.profile,
        host_context,
    }
}

fn resume_surface(
    shared: &Arc<SharedAdminSurfaceHostContext>,
    selection: AdminSurfaceSelection,
    paused: PausedAdminSurfaceInstance,
) -> Result<TrackedSurface, RuntimeError> {
    let listener = selection
        .tcp_listen_address
        .map(|requested| {
            let socket = paused
                .handoff_resources
                .iter()
                .find_map(|resource| match &resource.resource {
                    HandoffResource::TcpListener(socket)
                        if resource.name == TCP_LISTENER_RESOURCE =>
                    {
                        Some(socket)
                    }
                    _ => None,
                })
                .ok_or_else(|| {
                    RuntimeError::Config(
                        "transferred admin surface did not receive its TCP listener".to_string(),
                    )
                })?;
            Ok::<_, RuntimeError>(BoundAdminListener {
                requested,
                socket: socket.try_clone()?,
            })
        })
        .transpose()?;
    let surface = tracked_surface(shared, selection, listener);
    surface
        .host_context
        .set_handoff_resources(paused.handoff_resources);
    let result = surface.profile.resume_from_upgrade(
        &surface.instance_id,
        surface.surface_config_path.as_deref(),
        &paused.resume_payload,
        surface.host_context.host_api(),
    );
    surface.host_context.set_handoff_resources(Vec::new());
    result?;
    Ok(surface)
}

fn shutdown_surface(tracked: TrackedSurface) -> Result<(), RuntimeError> {
    tracked
        .profile
        .shutdown(&tracked.instance_id, tracked.host_context.host_api())?;
    Ok(())
}

fn same_surface(
    tracked: &TrackedSurface,
    selection: &revy_server_runtime::runtime::AdminSurfaceSelection,
) -> bool {
    tracked.surface_config_path == selection.surface_config_path
        && tracked.profile_id == selection.profile.profile_id().as_str()
        && tracked.profile.plugin_generation_id() == selection.profile.plugin_generation_id()
        && tracked
            .host_context
            .listener
            .as_ref()
            .map(|listener| listener.requested)
            == selection.tcp_listen_address
}

impl InstanceAdminSurfaceHostContext {
    fn host_api(self: &Arc<Self>) -> AdminSurfaceHostApiV9 {
        AdminSurfaceHostApiV9 {
            abi: mc_plugin_abi::CURRENT_PLUGIN_ABI,
            struct_size: std::mem::size_of::<AdminSurfaceHostApiV9>(),
            context: Arc::as_ptr(self) as *mut c_void,
            free_buffer: Some(host_free_buffer),
            retain_context: Some(host_retain_context),
            release_context: Some(host_release_context),
            log: Some(host_log),
            execute: Some(host_execute),
            permissions: Some(host_permissions),
            take_process_resource: Some(host_take_process_resource),
            publish_handoff_resource: Some(host_publish_handoff_resource),
            take_handoff_resource: Some(host_take_handoff_resource),
        }
    }
}

unsafe extern "C" fn host_free_buffer(buffer: OwnedBuffer) {
    if buffer.ptr.is_null() {
        return;
    }
    unsafe {
        let _ = Vec::from_raw_parts(buffer.ptr, buffer.len.min(buffer.cap), buffer.cap);
    }
}

unsafe extern "C" fn host_retain_context(context: *mut c_void) -> bool {
    if context.is_null()
        || !(context as usize)
            .is_multiple_of(std::mem::align_of::<InstanceAdminSurfaceHostContext>())
    {
        return false;
    }
    unsafe {
        Arc::increment_strong_count(context.cast::<InstanceAdminSurfaceHostContext>());
    }
    true
}

unsafe extern "C" fn host_release_context(context: *mut c_void) {
    if context.is_null()
        || !(context as usize)
            .is_multiple_of(std::mem::align_of::<InstanceAdminSurfaceHostContext>())
    {
        return;
    }
    unsafe {
        Arc::decrement_strong_count(context.cast::<InstanceAdminSurfaceHostContext>());
    }
}

unsafe fn context_from_ptr<'a>(context: *mut c_void) -> &'a InstanceAdminSurfaceHostContext {
    unsafe { &*(context.cast::<InstanceAdminSurfaceHostContext>()) }
}

unsafe fn utf8_slice_to_string(slice: Utf8Slice) -> Result<String, String> {
    let bytes = unsafe { std::slice::from_raw_parts(slice.ptr, slice.len) };
    std::str::from_utf8(bytes)
        .map(|value| value.to_string())
        .map_err(|_| "invalid utf-8".to_string())
}

unsafe fn byte_slice_to_vec(slice: ByteSlice) -> Vec<u8> {
    unsafe { std::slice::from_raw_parts(slice.ptr, slice.len) }.to_vec()
}

unsafe extern "C" fn host_log(_context: *mut c_void, level: u32, message: Utf8Slice) {
    if let Ok(message) = unsafe { utf8_slice_to_string(message) } {
        eprintln!("admin-surface[{level}]: {message}");
    }
}

unsafe extern "C" fn host_execute(
    context: *mut c_void,
    principal_id: Utf8Slice,
    request: ByteSlice,
    output: *mut OwnedBuffer,
    error_out: *mut OwnedBuffer,
) -> PluginStatus {
    let context = unsafe { context_from_ptr(context) };
    let principal_id = match unsafe { utf8_slice_to_string(principal_id) } {
        Ok(principal_id) => principal_id,
        Err(error) => {
            write_error_buffer(error_out, error);
            return PluginStatus::INTERNAL;
        }
    };
    let request = match serde_json::from_slice::<plugin_admin::AdminRequest>(&unsafe {
        byte_slice_to_vec(request)
    }) {
        Ok(request) => request,
        Err(error) => {
            write_error_buffer(
                error_out,
                format!("failed to decode admin request: {error}"),
            );
            return PluginStatus::INTERNAL;
        }
    };
    let response = match context.shared.runtime_handle.block_on(
        context
            .shared
            .control_plane
            .execute_surface(&principal_id, request),
    ) {
        response => response,
    };
    match serde_json::to_vec(&response) {
        Ok(bytes) => {
            write_owned_buffer(output, bytes);
            PluginStatus::OK
        }
        Err(error) => {
            write_error_buffer(
                error_out,
                format!("failed to encode admin response: {error}"),
            );
            PluginStatus::INTERNAL
        }
    }
}

unsafe extern "C" fn host_permissions(
    context: *mut c_void,
    principal_id: Utf8Slice,
    output: *mut OwnedBuffer,
    error_out: *mut OwnedBuffer,
) -> PluginStatus {
    let context = unsafe { context_from_ptr(context) };
    let principal_id = match unsafe { utf8_slice_to_string(principal_id) } {
        Ok(principal_id) => principal_id,
        Err(error) => {
            write_error_buffer(error_out, error);
            return PluginStatus::INTERNAL;
        }
    };
    let permissions = match context.shared.runtime_handle.block_on(
        context
            .shared
            .control_plane
            .surface_permissions_for_principal(&principal_id),
    ) {
        Ok(permissions) => permissions,
        Err(error) => {
            write_error_buffer(error_out, error.to_string());
            return PluginStatus::INTERNAL;
        }
    };
    match serde_json::to_vec(&permissions) {
        Ok(bytes) => {
            write_owned_buffer(output, bytes);
            PluginStatus::OK
        }
        Err(error) => {
            write_error_buffer(
                error_out,
                format!("failed to encode admin permissions: {error}"),
            );
            PluginStatus::INTERNAL
        }
    }
}

unsafe extern "C" fn host_take_process_resource(
    context: *mut c_void,
    name: Utf8Slice,
    present_out: *mut bool,
    output: *mut OwnedBuffer,
    error_out: *mut OwnedBuffer,
) -> PluginStatus {
    let context = unsafe { context_from_ptr(context) };
    let name = match unsafe { utf8_slice_to_string(name) } {
        Ok(name) => name,
        Err(error) => {
            write_error_buffer(error_out, error);
            return PluginStatus::INTERNAL;
        }
    };
    let resource = if context
        .unclaimed_resources
        .lock()
        .expect("admin surface resource claims mutex should not be poisoned")
        .remove(&name)
    {
        match context.duplicate_resource(&name) {
            Ok(resource) => Some(resource),
            Err(error) => {
                write_error_buffer(
                    error_out,
                    format!("failed to acquire admin resource {name}: {error}"),
                );
                return PluginStatus::INTERNAL;
            }
        }
    } else {
        None
    };
    unsafe {
        if !present_out.is_null() {
            *present_out = resource.is_some();
        }
    }
    let Some(resource) = resource else {
        return PluginStatus::OK;
    };
    match serde_json::to_vec(&resource) {
        Ok(bytes) => {
            write_owned_buffer(output, bytes);
            PluginStatus::OK
        }
        Err(error) => {
            write_error_buffer(
                error_out,
                format!("failed to encode process resource: {error}"),
            );
            PluginStatus::INTERNAL
        }
    }
}

unsafe extern "C" fn host_publish_handoff_resource(
    context: *mut c_void,
    name: Utf8Slice,
    resource: ByteSlice,
    error_out: *mut OwnedBuffer,
) -> PluginStatus {
    let context = unsafe { context_from_ptr(context) };
    let name = match unsafe { utf8_slice_to_string(name) } {
        Ok(name) => name,
        Err(error) => {
            write_error_buffer(error_out, error);
            return PluginStatus::INTERNAL;
        }
    };
    let resource = match serde_json::from_slice::<AdminSurfaceResource>(&unsafe {
        byte_slice_to_vec(resource)
    }) {
        Ok(resource) => resource,
        Err(error) => {
            write_error_buffer(
                error_out,
                format!("failed to decode handoff resource: {error}"),
            );
            return PluginStatus::INTERNAL;
        }
    };
    // SAFETY: the plugin relinquishes ownership when publishing a supported native resource.
    let resource = match unsafe { HandoffResource::from_plugin(resource) } {
        Ok(resource) => resource,
        Err(error) => {
            write_error_buffer(error_out, error.to_string());
            return PluginStatus::INTERNAL;
        }
    };
    context
        .handoff_resources
        .lock()
        .expect("admin surface handoff resources mutex should not be poisoned")
        .insert(name, resource);
    PluginStatus::OK
}

unsafe extern "C" fn host_take_handoff_resource(
    context: *mut c_void,
    name: Utf8Slice,
    present_out: *mut bool,
    output: *mut OwnedBuffer,
    error_out: *mut OwnedBuffer,
) -> PluginStatus {
    let context = unsafe { context_from_ptr(context) };
    let name = match unsafe { utf8_slice_to_string(name) } {
        Ok(name) => name,
        Err(error) => {
            write_error_buffer(error_out, error);
            return PluginStatus::INTERNAL;
        }
    };
    let resource = context
        .handoff_resources
        .lock()
        .expect("admin surface handoff resources mutex should not be poisoned")
        .remove(&name)
        .map(HandoffResource::into_plugin);
    unsafe {
        if !present_out.is_null() {
            *present_out = resource.is_some();
        }
    }
    let Some(resource) = resource else {
        return PluginStatus::OK;
    };
    match serde_json::to_vec(&resource) {
        Ok(bytes) => {
            write_owned_buffer(output, bytes);
            PluginStatus::OK
        }
        Err(error) => {
            write_error_buffer(
                error_out,
                format!("failed to encode handoff resource: {error}"),
            );
            PluginStatus::INTERNAL
        }
    }
}

fn write_owned_buffer(output: *mut OwnedBuffer, mut bytes: Vec<u8>) {
    if output.is_null() {
        return;
    }
    unsafe {
        *output = OwnedBuffer {
            ptr: bytes.as_mut_ptr(),
            len: bytes.len(),
            cap: bytes.capacity(),
        };
        std::mem::forget(bytes);
    }
}

fn write_error_buffer(error_out: *mut OwnedBuffer, message: String) {
    write_owned_buffer(error_out, message.into_bytes());
}

impl InstanceAdminSurfaceHostContext {
    fn set_handoff_resources(&self, resources: Vec<PausedAdminSurfaceResource>) {
        *self
            .handoff_resources
            .lock()
            .expect("admin surface handoff resources mutex should not be poisoned") = resources
            .into_iter()
            .map(|resource| (resource.name, resource.resource))
            .collect();
    }

    fn duplicate_resource(&self, name: &str) -> std::io::Result<AdminSurfaceResource> {
        if name == TCP_LISTENER_RESOURCE
            && let Some(listener) = &self.listener
        {
            return Ok(HandoffResource::TcpListener(listener.socket.try_clone()?).into_plugin());
        }
        duplicate_stdio(name)
    }
}

#[cfg(unix)]
fn duplicate_stdio(name: &str) -> std::io::Result<AdminSurfaceResource> {
    let fd = match name {
        "stdio.stdin" => libc::STDIN_FILENO,
        "stdio.stdout" => libc::STDOUT_FILENO,
        "stdio.stderr" => libc::STDERR_FILENO,
        _ => return Err(std::io::Error::other("unknown admin process resource")),
    };
    dup_fd(fd).map(fd_resource)
}

#[cfg(windows)]
fn duplicate_stdio(name: &str) -> std::io::Result<AdminSurfaceResource> {
    let handle = match name {
        "stdio.stdin" => std::io::stdin().as_raw_handle(),
        "stdio.stdout" => std::io::stdout().as_raw_handle(),
        "stdio.stderr" => std::io::stderr().as_raw_handle(),
        _ => return Err(std::io::Error::other("unknown admin process resource")),
    };
    dup_handle(handle).map(handle_resource)
}

#[cfg(unix)]
fn dup_fd(fd: RawFd) -> Result<RawFd, std::io::Error> {
    let duplicated = unsafe { libc::dup(fd) };
    if duplicated < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(duplicated)
    }
}

#[cfg(unix)]
fn fd_resource(fd: RawFd) -> AdminSurfaceResource {
    AdminSurfaceResource::NativeHandle {
        handle_kind: "fd".to_string(),
        raw_handle: fd as u64,
    }
}

#[cfg(windows)]
fn dup_handle(handle: RawHandle) -> Result<RawHandle, std::io::Error> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::other("standard handle was not available"));
    }
    let current_process = unsafe { GetCurrentProcess() };
    let mut duplicated: HANDLE = std::ptr::null_mut();
    let ok = unsafe {
        DuplicateHandle(
            current_process,
            handle as HANDLE,
            current_process,
            &mut duplicated,
            0,
            0,
            DUPLICATE_SAME_ACCESS,
        )
    };
    if ok == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(duplicated as RawHandle)
    }
}

#[cfg(windows)]
fn handle_resource(handle: RawHandle) -> AdminSurfaceResource {
    AdminSurfaceResource::NativeHandle {
        handle_kind: "handle".to_string(),
        raw_handle: handle as usize as u64,
    }
}
