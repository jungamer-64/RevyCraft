use mc_plugin_contract::codec::admin_surface::AdminSurfaceResource;
use revy_server_runtime::RuntimeError;
use std::net::TcpListener;
use tokio::sync::oneshot;

pub(crate) struct PausedAdminSurfaceResource {
    pub(crate) name: String,
    pub(crate) resource: HandoffResource,
}

pub(crate) enum HandoffResource {
    Bytes(Vec<u8>),
    TcpListener(TcpListener),
}

impl HandoffResource {
    /// # Safety
    ///
    /// A native resource must be a live, exclusively owned TCP listener handed off by the plugin.
    pub(crate) unsafe fn from_plugin(resource: AdminSurfaceResource) -> Result<Self, RuntimeError> {
        match resource {
            AdminSurfaceResource::Bytes(bytes) => Ok(Self::Bytes(bytes)),
            AdminSurfaceResource::NativeHandle {
                handle_kind,
                raw_handle,
            } if handle_kind == "tcp-listener" => {
                #[cfg(unix)]
                let socket = {
                    use std::os::fd::FromRawFd;
                    let fd = i32::try_from(raw_handle).map_err(|_| {
                        RuntimeError::Config("invalid admin listener descriptor".to_string())
                    })?;
                    // SAFETY: the plugin transferred ownership as required by this boundary.
                    unsafe { TcpListener::from_raw_fd(fd) }
                };
                #[cfg(windows)]
                let socket = {
                    use std::os::windows::io::FromRawSocket;
                    let raw = raw_handle.try_into().map_err(|_| {
                        RuntimeError::Config("invalid admin listener socket".to_string())
                    })?;
                    // SAFETY: the plugin transferred ownership as required by this boundary.
                    unsafe { TcpListener::from_raw_socket(raw) }
                };
                Ok(Self::TcpListener(socket))
            }
            AdminSurfaceResource::NativeHandle { handle_kind, .. } => Err(RuntimeError::Config(
                format!("unsupported admin native resource {handle_kind}"),
            )),
        }
    }

    pub(crate) fn into_plugin(self) -> AdminSurfaceResource {
        match self {
            Self::Bytes(bytes) => AdminSurfaceResource::Bytes(bytes),
            Self::TcpListener(listener) => {
                #[cfg(unix)]
                let raw_handle = std::os::fd::IntoRawFd::into_raw_fd(listener) as u64;
                #[cfg(windows)]
                let raw_handle =
                    std::os::windows::io::IntoRawSocket::into_raw_socket(listener) as u64;
                AdminSurfaceResource::NativeHandle {
                    handle_kind: "tcp-listener".to_string(),
                    raw_handle,
                }
            }
        }
    }
}

pub(crate) struct PausedAdminSurfaceInstance {
    pub(crate) instance_id: String,
    pub(crate) resume_payload: Vec<u8>,
    pub(crate) handoff_resources: Vec<PausedAdminSurfaceResource>,
}

pub(crate) struct PausedProcessSurfaces {
    pub(crate) admin_surfaces: Vec<PausedAdminSurfaceInstance>,
}

pub(crate) enum ProcessSurfaceCommand {
    PauseForUpgrade {
        ack_tx: oneshot::Sender<Result<PausedProcessSurfaces, RuntimeError>>,
    },
    ResumeAfterUpgradeRollback {
        paused: PausedProcessSurfaces,
        ack_tx: oneshot::Sender<Result<(), RuntimeError>>,
    },
}
