//! The Desktop's client side of Remote Hosts, without Tauri: the ssh transport, the protocol
//! link, managed install, per-Host supervision and the attachment table. The Desktop wraps
//! [`Manager`] in Tauri commands and events; tests drive it against a real `xshelld`.

pub mod access;
mod action_targets;
mod attachments;
pub mod cancel;
pub mod config;
pub mod cross_host;
pub mod desktop_install;
pub mod desktop_reg;
pub mod dial;
pub mod errors;
pub mod handle;
pub mod install;
pub mod link;
pub mod local;
pub mod manager;
pub mod process;
pub mod release;
pub mod ring;
pub mod ssh_config;
pub mod stage;
pub mod status;
pub mod supervisor;
pub mod transport;
#[cfg(unix)]
pub mod trial;
pub mod version;

pub use access::HostAccess;
pub use cancel::CancelToken;
pub use config::{HostConfig, HOST_ID_PATTERN, LOCAL_HOST_ID};
pub use desktop_reg::DesktopInstall;
#[cfg(windows)]
pub use dial::NamedPipeDialer;
#[cfg(unix)]
pub use dial::UnixSocketDialer;
pub use dial::{connect_local, Connection, DialError, Dialed, Dialer, LocalStream};
pub use errors::{HostError, HostErrorCode, HostErrorHint, RightsError, SwitchError};
pub use handle::{HostHandle, TermSink};
pub use install::{BinarySource, ChainSource, DirSource, Fetched, FileSource, Origin, Wanted};
pub use link::{OwnerPush, Waiter};
pub use local::{LocalDaemon, LocalDaemonConfig, LocalDialer, StartGate};
pub use manager::{Manager, ManagerConfig, Observer, OwnerAnswer, OwnerReply, RingAdminCall};
pub use release::{
    Channel, LatestReleases, NoReleases, ReleaseDownload, ReleaseFetchError, ReleaseSource,
    SignedBuild,
};
pub use status::{HostSnapshot, HostStatus, HostTestResult, Phase, StatusKind, UpdateSource};
pub use transport::{LocalShellTransport, SshTransport, Transport, TransportFactory};
