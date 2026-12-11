mod fuse_mounts;

use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::ffi::OsString;
use std::fmt;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::encrypted_volumes::{
    has_filesystem, udisks_row_kind, unlock, unlock_with_saved_passphrase, PassphraseRetention,
    SavedPassphraseUnlock, UdisksRowKind, UdisksVolume, UnlockedStorageDevice,
};
use crate::gvfs_devices;
use crate::storage_device_visibility::{
    udisks_device_is_visible, DesktopUserContext, UdisksFstabEntry, UdisksVisibilityFacts,
};
use thiserror::Error;
use udisks2::zbus::names::OwnedInterfaceName;
use udisks2::zbus::zvariant::{Array, ObjectPath, OwnedObjectPath, OwnedValue, Str};
use udisks2::{standard_options, Client};

const BLOCK_INTERFACE: &str = "org.freedesktop.UDisks2.Block";
const DRIVE_INTERFACE: &str = "org.freedesktop.UDisks2.Drive";
pub(crate) const FILESYSTEM_INTERFACE: &str = "org.freedesktop.UDisks2.Filesystem";
const LOOP_INTERFACE: &str = "org.freedesktop.UDisks2.Loop";
/// `gio::VolumeMonitor` 首次经 D-Bus 拉起远端服务时可能阻塞数十秒；超时先返回本地设备，
/// 并在后台就绪后由 `storage_changes` 补刷一次。
const GVFS_DEVICE_LOAD_TIMEOUT: Duration = Duration::from_secs(2);

type InterfaceProperties = HashMap<String, OwnedValue>;
type ObjectInterfaces = HashMap<OwnedInterfaceName, InterfaceProperties>;
type ManagedObjects = HashMap<OwnedObjectPath, ObjectInterfaces>;

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum StorageDeviceId {
    UdisksObject(String),
    GvfsVolume(String),
    FuseMount(String),
}

impl StorageDeviceId {
    pub fn new(value: impl Into<String>) -> Self {
        Self::UdisksObject(value.into())
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::UdisksObject(value) | Self::GvfsVolume(value) | Self::FuseMount(value) => value,
        }
    }
}

impl fmt::Display for StorageDeviceId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UdisksObject(value) => write!(formatter, "udisks:{value}"),
            Self::GvfsVolume(value) => write!(formatter, "gvfs:{value}"),
            Self::FuseMount(value) => write!(formatter, "fuse:{value}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageDeviceAccess {
    LocalFilesystem,
    RemoteFilesystem,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageDeviceRemoval {
    Eject,
    SafelyRemove,
}

/// 卷走到哪一步了：加密分区先要解锁才谈得上挂载，所以锁着是同一条线上更前面的一步。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorageDeviceMountState {
    Mounted(Vec<PathBuf>),
    Unmounted,
    Locked,
}

impl StorageDeviceMountState {
    pub fn mount_points(&self) -> &[PathBuf] {
        match self {
            Self::Mounted(paths) => paths,
            Self::Unmounted | Self::Locked => &[],
        }
    }

    pub fn primary_mount_path(&self) -> Option<&Path> {
        self.mount_points().first().map(PathBuf::as_path)
    }

    pub fn is_mounted(&self) -> bool {
        matches!(self, Self::Mounted(paths) if !paths.is_empty())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageDevice {
    pub id: StorageDeviceId,
    pub label: String,
    pub device_path: Option<PathBuf>,
    pub filesystem_type: String,
    pub size_bytes: u64,
    pub mount_state: StorageDeviceMountState,
    pub access: StorageDeviceAccess,
    pub is_removable: bool,
    pub can_mount: bool,
    pub can_unmount: bool,
    pub can_eject: bool,
    pub can_power_off: bool,
    pub removal: Option<StorageDeviceRemoval>,
}

impl StorageDevice {
    pub fn is_mounted(&self) -> bool {
        self.mount_state.is_mounted()
    }

    pub fn primary_mount_path(&self) -> Option<&Path> {
        self.mount_state.primary_mount_path()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageDeviceProvider {
    Udisks,
    Gvfs,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageDeviceProviderFailure {
    pub provider: StorageDeviceProvider,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StorageDeviceSnapshot {
    pub devices: Vec<StorageDevice>,
    pub provider_failures: Vec<StorageDeviceProviderFailure>,
}

#[derive(Debug, Error)]
pub enum StorageDeviceError {
    #[error("UDisks2 error: {0}")]
    UDisks(#[from] udisks2::Error),
    #[error("D-Bus error: {0}")]
    Dbus(#[from] udisks2::zbus::Error),
    #[error("D-Bus object manager error: {0}")]
    Fdo(#[from] udisks2::zbus::fdo::Error),
    #[error("D-Bus object path error: {0}")]
    ObjectPath(#[from] udisks2::zbus::zvariant::Error),
    #[error("GVfs error: {0}")]
    Gvfs(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("umount {path:?}: {source}")]
    UnmountIo {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("umount {path:?}: {status}: {stderr}")]
    UnmountFailed {
        path: PathBuf,
        status: std::process::ExitStatus,
        stderr: String,
    },
    #[error("storage device action is unavailable: {0}")]
    ActionUnavailable(&'static str),
    #[error("the encrypted volume is locked")]
    Locked,
    #[error("the unlocked volume has no filesystem that can be mounted")]
    NoFilesystem,
    #[error("{0}")]
    Unlock(String),
    #[error("keyring error: {0}")]
    Keyring(String),
}

impl From<Infallible> for StorageDeviceError {
    fn from(value: Infallible) -> Self {
        match value {}
    }
}

pub async fn load_storage_devices() -> StorageDeviceSnapshot {
    let gvfs_was_initializing = !crate::gio_runtime::volume_monitor_is_ready();
    let (udisks_result, gvfs_result, mounts) = tokio::join!(
        load_udisks_storage_devices(),
        load_gvfs_storage_devices_with_timeout(
            GVFS_DEVICE_LOAD_TIMEOUT,
            gvfs_was_initializing,
            gvfs_devices::load_gvfs_storage_devices(),
            crate::gio_runtime::mark_volume_monitor_refresh_deferred,
        ),
        fuse_mounts::load(),
    );
    merge_storage_device_results(
        udisks_result.map_err(|error| error.to_string()),
        gvfs_result,
        mounts,
    )
}

async fn load_gvfs_storage_devices_with_timeout<F>(
    timeout: Duration,
    was_initializing: bool,
    load: F,
    on_deferred_timeout: impl FnOnce(),
) -> Result<Vec<StorageDevice>, String>
where
    F: std::future::Future<Output = Result<Vec<StorageDevice>, gvfs_devices::GvfsDeviceError>>,
{
    match tokio::time::timeout(timeout, load).await {
        Ok(result) => result.map_err(|error| error.to_string()),
        Err(_) => {
            if was_initializing {
                on_deferred_timeout();
            }
            let message = format!("GVfs volume monitor did not respond within {timeout:?}");
            tracing::warn!(
                timeout_ms = timeout.as_millis(),
                was_initializing,
                "{message}; returning local devices first"
            );
            Err(message)
        }
    }
}

fn merge_storage_device_results(
    udisks_result: Result<Vec<StorageDevice>, String>,
    gvfs_result: Result<Vec<StorageDevice>, String>,
    mut mounts: Vec<fuse_mounts::FuseMount>,
) -> StorageDeviceSnapshot {
    let mut snapshot = StorageDeviceSnapshot::default();
    for (provider, devices) in [
        (StorageDeviceProvider::Udisks, udisks_result),
        (StorageDeviceProvider::Gvfs, gvfs_result),
    ] {
        match devices {
            Ok(devices) => snapshot.devices.extend(devices),
            Err(message) => snapshot
                .provider_failures
                .push(StorageDeviceProviderFailure { provider, message }),
        }
    }
    let claimed: HashSet<_> = snapshot
        .devices
        .iter()
        .flat_map(|device| device.mount_state.mount_points())
        .collect();
    mounts.retain(|mount| !claimed.contains(&mount.path));
    snapshot
        .devices
        .extend(mounts.into_iter().map(StorageDevice::from));
    snapshot.devices.sort_by(|left, right| {
        left.label
            .to_lowercase()
            .cmp(&right.label.to_lowercase())
            .then_with(|| left.id.cmp(&right.id))
    });
    snapshot
}

async fn load_udisks_storage_devices() -> Result<Vec<StorageDevice>, StorageDeviceError> {
    let client = Client::new().await?;
    // 一次 GetManagedObjects 已经带齐全部 Block/Filesystem/Loop/Drive 属性；
    // 直接从这份快照解析，避免 udisks2::Object::{block,filesystem,loop,drive}
    // 每次重新发一次全量 GetManagedObjects 造成的 O(N²) D-Bus 风暴。
    let managed_objects = client.object_manager().get_managed_objects().await?;
    let user = DesktopUserContext::from_process_environment();
    Ok(storage_devices_from_managed_objects(
        &managed_objects,
        &user,
    ))
}

fn storage_devices_from_managed_objects(
    managed_objects: &ManagedObjects,
    user: &DesktopUserContext,
) -> Vec<StorageDevice> {
    let mut devices = Vec::new();

    for (object_path, interfaces) in managed_objects {
        let content = match udisks_row_kind(interfaces) {
            UdisksRowKind::Skipped => continue,
            UdisksRowKind::Filesystem => RowContent::Filesystem(object_path.clone()),
            UdisksRowKind::Encrypted { cleartext: None } => RowContent::Locked,
            UdisksRowKind::Encrypted {
                cleartext: Some(cleartext),
            } => match managed_objects.get(&cleartext) {
                Some(cleartext_interfaces) if has_filesystem(cleartext_interfaces) => {
                    RowContent::Filesystem(cleartext)
                }
                _ => RowContent::NoFilesystem,
            },
        };
        let row = UdisksRow {
            id: object_path,
            interfaces,
            content,
        };
        if let Some(device) = storage_device_from_row(managed_objects, row, user) {
            devices.push(device);
        }
    }

    devices.sort_by(|left, right| {
        left.label
            .to_lowercase()
            .cmp(&right.label.to_lowercase())
            .then_with(|| left.id.cmp(&right.id))
    });
    devices
}

pub async fn mount_storage_device(id: StorageDeviceId) -> Result<PathBuf, StorageDeviceError> {
    match id {
        StorageDeviceId::FuseMount(_) => Err(StorageDeviceError::ActionUnavailable("mount")),
        StorageDeviceId::GvfsVolume(identity) => gvfs_devices::mount_gvfs_storage_device(identity)
            .await
            .map_err(|error| StorageDeviceError::Gvfs(Box::new(error))),
        StorageDeviceId::UdisksObject(object_path) => {
            let client = Client::new().await?;
            UdisksVolume::resolve(&client, object_path)
                .await?
                .mount()
                .await
        }
    }
}

/// 锁着的加密分区：先用钥匙串里存的密码试。
pub async fn unlock_storage_device_with_saved_passphrase(
    id: StorageDeviceId,
) -> Result<SavedPassphraseUnlock, StorageDeviceError> {
    let StorageDeviceId::UdisksObject(object_path) = id else {
        return Err(StorageDeviceError::ActionUnavailable(
            "device is not encrypted",
        ));
    };
    let client = Client::new().await?;
    let volume = UdisksVolume::resolve(&client, object_path).await?;
    unlock_with_saved_passphrase(&client, &volume).await
}

/// 用解锁框里输入的密码解锁并挂载。
pub async fn unlock_storage_device(
    id: StorageDeviceId,
    passphrase: String,
    retention: PassphraseRetention,
) -> Result<UnlockedStorageDevice, StorageDeviceError> {
    let StorageDeviceId::UdisksObject(object_path) = id else {
        return Err(StorageDeviceError::ActionUnavailable(
            "device is not encrypted",
        ));
    };
    let client = Client::new().await?;
    let volume = UdisksVolume::resolve(&client, object_path).await?;
    unlock(&client, &volume, &passphrase, retention).await
}

pub async fn unmount_storage_device(id: StorageDeviceId) -> Result<(), StorageDeviceError> {
    match id {
        StorageDeviceId::FuseMount(identity) => fuse_mounts::unmount(identity).await,
        StorageDeviceId::GvfsVolume(identity) => {
            gvfs_devices::unmount_gvfs_storage_device(identity)
                .await
                .map_err(|error| StorageDeviceError::Gvfs(Box::new(error)))
        }
        StorageDeviceId::UdisksObject(object_path) => {
            let client = Client::new().await?;
            UdisksVolume::resolve(&client, object_path)
                .await?
                .unmount()
                .await
        }
    }
}

pub async fn eject_or_power_off_storage_device(
    id: StorageDeviceId,
) -> Result<(), StorageDeviceError> {
    match id {
        StorageDeviceId::FuseMount(_) => Err(StorageDeviceError::ActionUnavailable("eject")),
        StorageDeviceId::GvfsVolume(identity) => gvfs_devices::remove_gvfs_storage_device(identity)
            .await
            .map_err(|error| StorageDeviceError::Gvfs(Box::new(error))),
        StorageDeviceId::UdisksObject(object_path) => {
            let client = Client::new().await?;
            let volume = UdisksVolume::resolve(&client, object_path).await?;
            volume.unmount().await?;
            let block = volume.device().block().await?;
            let drive = client.drive_for_block(&block).await?;

            if drive.can_power_off().await.unwrap_or(false) {
                drive.power_off(standard_options(false)).await?;
                return Ok(());
            }
            if drive.ejectable().await.unwrap_or(false) {
                drive.eject(standard_options(false)).await?;
                return Ok(());
            }

            Err(StorageDeviceError::ActionUnavailable(
                "device cannot be ejected or safely removed",
            ))
        }
    }
}

/// 设备列表里的一行。`interfaces` 是这一行自己：普通分区，或加密分区的承载设备；`content`
/// 是要显示、挂载的文件系统，普通分区就是它自己，加密分区解锁后是明文设备。
struct UdisksRow<'a> {
    id: &'a OwnedObjectPath,
    interfaces: &'a ObjectInterfaces,
    content: RowContent,
}

enum RowContent {
    Filesystem(OwnedObjectPath),
    /// 锁着的加密分区。
    Locked,
    /// 解锁了，但里面不是能直接挂载的文件系统（LVM 等）。
    NoFilesystem,
}

fn storage_device_from_row(
    managed_objects: &ManagedObjects,
    row: UdisksRow<'_>,
    user: &DesktopUserContext,
) -> Option<StorageDevice> {
    let block = interface_props(row.interfaces, BLOCK_INTERFACE)?;
    let (content_block, mount_points) = match &row.content {
        RowContent::Filesystem(content_path) => {
            let content_interfaces = managed_objects.get(content_path)?;
            let filesystem = interface_props(content_interfaces, FILESYSTEM_INTERFACE)?;
            let mount_points = prop_bytestring_list(filesystem, "MountPoints")
                .into_iter()
                .filter_map(path_from_udisks_bytes)
                .collect::<Vec<_>>();
            let content_block = interface_props(content_interfaces, BLOCK_INTERFACE)?;
            (Some(content_block), mount_points)
        }
        RowContent::Locked | RowContent::NoFilesystem => (None, Vec::new()),
    };
    // 解锁了就按里面的文件系统判（GVfs 对明文设备的判法）；锁着按加密分区自己。
    let shown_block = content_block.unwrap_or(block);
    let configuration = udisks_configuration(shown_block);
    let facts = UdisksVisibilityFacts {
        hint_ignore: prop_bool(block, "HintIgnore") || prop_bool(shown_block, "HintIgnore"),
        fstab_entries: configuration.fstab_entries,
        crypttab_visibility: configuration.crypttab_visibility,
        mount_points: mount_points.clone(),
        loop_setup_by_uid: interface_props(row.interfaces, LOOP_INTERFACE)
            .and_then(|loop_props| prop_u32(loop_props, "SetupByUID")),
    };
    if !udisks_device_is_visible(&facts, user) {
        return None;
    }

    let drive = prop_object_path(block, "Drive")
        .and_then(|drive_path| managed_objects.get(&drive_path))
        .and_then(|drive_interfaces| interface_props(drive_interfaces, DRIVE_INTERFACE));
    let is_removable = drive.is_some_and(|drive| {
        prop_bool(drive, "Removable")
            || prop_bool(drive, "MediaRemovable")
            || matches!(
                prop_string(drive, "ConnectionBus").as_str(),
                "usb" | "firewire"
            )
    });
    let device_path = prop_bytestring(block, "PreferredDevice")
        .and_then(path_from_udisks_bytes)
        .or_else(|| prop_bytestring(block, "Device").and_then(path_from_udisks_bytes));
    let filesystem_type = prop_string(shown_block, "IdType");
    let size_bytes = prop_u64(shown_block, "Size");
    let (can_eject, can_power_off, drive_label) = match drive {
        Some(drive) => (
            prop_bool(drive, "Ejectable"),
            prop_bool(drive, "CanPowerOff"),
            Some(DriveLabelParts {
                vendor: prop_string(drive, "Vendor"),
                model: prop_string(drive, "Model"),
            }),
        ),
        None => (false, false, None),
    };
    let label = storage_device_label(
        prop_string(shown_block, "HintName"),
        prop_string(shown_block, "IdLabel"),
        drive_label,
        device_path.as_deref(),
        &filesystem_type,
    );
    let mount_state = match row.content {
        RowContent::Locked => StorageDeviceMountState::Locked,
        _ if mount_points.is_empty() => StorageDeviceMountState::Unmounted,
        _ => StorageDeviceMountState::Mounted(mount_points),
    };
    // 解锁了但里面挂载不了的（LVM 等），里面的卷各自成行，这一行只剩弹出。
    let can_mount = !matches!(row.content, RowContent::NoFilesystem);

    let can_unmount = mount_state.is_mounted();
    Some(StorageDevice {
        id: StorageDeviceId::UdisksObject(row.id.to_string()),
        label,
        device_path,
        filesystem_type,
        size_bytes,
        mount_state,
        access: StorageDeviceAccess::LocalFilesystem,
        is_removable,
        can_mount,
        can_unmount,
        can_eject,
        can_power_off,
        removal: if can_power_off {
            Some(StorageDeviceRemoval::SafelyRemove)
        } else if can_eject {
            Some(StorageDeviceRemoval::Eject)
        } else {
            None
        },
    })
}

/// `Block.Configuration` 里和可见性有关的部分：fstab 行和 crypttab 的 `x-gvfs-show` / `x-gvfs-hide`。
#[derive(Default)]
struct UdisksConfiguration {
    fstab_entries: Vec<UdisksFstabEntry>,
    crypttab_visibility: Option<bool>,
}

fn udisks_configuration(block: &InterfaceProperties) -> UdisksConfiguration {
    let Some(raw) = block.get("Configuration") else {
        return UdisksConfiguration::default();
    };
    let Ok(array) = raw.downcast_ref::<Array<'_>>() else {
        return UdisksConfiguration::default();
    };
    if array.is_empty() {
        return UdisksConfiguration::default();
    }
    let Ok(cloned) = raw.try_clone() else {
        return UdisksConfiguration::default();
    };
    let Ok(configuration) = Vec::<(String, HashMap<String, OwnedValue>)>::try_from(cloned) else {
        return UdisksConfiguration::default();
    };
    let mut parsed = UdisksConfiguration::default();
    for (entry_type, values) in &configuration {
        match entry_type.as_str() {
            "fstab" => parsed
                .fstab_entries
                .extend(fstab_entry_from_udisks_values(values)),
            "crypttab" => {
                parsed.crypttab_visibility = parsed
                    .crypttab_visibility
                    .or_else(|| gvfs_visibility_override(&bytestring_text(values.get("options"))));
            }
            _ => {}
        }
    }
    parsed
}

fn fstab_entry_from_udisks_values(
    values: &HashMap<String, OwnedValue>,
) -> Option<UdisksFstabEntry> {
    let dir = path_from_udisks_bytes(udisks_bytestring_value(values.get("dir")?)?)?;
    Some(UdisksFstabEntry {
        dir,
        visibility_override: gvfs_visibility_override(&bytestring_text(values.get("opts"))),
    })
}

fn bytestring_text(value: Option<&OwnedValue>) -> String {
    value
        .and_then(udisks_bytestring_value)
        .map(|bytes| String::from_utf8_lossy(&trim_nul_bytes(bytes)).into_owned())
        .unwrap_or_default()
}

fn gvfs_visibility_override(options: &str) -> Option<bool> {
    if options.split(',').any(|option| option == "x-gvfs-show") {
        Some(true)
    } else if options.split(',').any(|option| option == "x-gvfs-hide") {
        Some(false)
    } else {
        None
    }
}

/// UDisks encodes `fstab` fields as `ay` bytestrings, which zvariant surfaces
/// as an array of `u8` values.
fn udisks_bytestring_value(value: &OwnedValue) -> Option<Vec<u8>> {
    let array = value.downcast_ref::<Array<'_>>().ok()?;
    array
        .iter()
        .map(|item| item.downcast_ref::<u8>())
        .collect::<Result<Vec<u8>, _>>()
        .ok()
}

fn interface_props<'a>(
    interfaces: &'a ObjectInterfaces,
    expected: &str,
) -> Option<&'a InterfaceProperties> {
    interfaces
        .iter()
        .find(|(name, _)| name.as_str() == expected)
        .map(|(_, props)| props)
}

fn prop_bool(props: &InterfaceProperties, key: &str) -> bool {
    props
        .get(key)
        .and_then(|value| value.downcast_ref::<bool>().ok())
        .unwrap_or(false)
}

fn prop_u32(props: &InterfaceProperties, key: &str) -> Option<u32> {
    props
        .get(key)
        .and_then(|value| value.downcast_ref::<u32>().ok())
}

fn prop_u64(props: &InterfaceProperties, key: &str) -> u64 {
    props
        .get(key)
        .and_then(|value| value.downcast_ref::<u64>().ok())
        .unwrap_or(0)
}

fn prop_string(props: &InterfaceProperties, key: &str) -> String {
    props
        .get(key)
        .and_then(|value| value.downcast_ref::<Str<'_>>().ok())
        .map(|text| text.to_string())
        .unwrap_or_default()
}

fn prop_object_path(props: &InterfaceProperties, key: &str) -> Option<OwnedObjectPath> {
    let path = props.get(key)?.downcast_ref::<ObjectPath<'_>>().ok()?;
    (path.as_str() != "/").then(|| path.into())
}

fn prop_bytestring(props: &InterfaceProperties, key: &str) -> Option<Vec<u8>> {
    props.get(key).and_then(udisks_bytestring_value)
}

fn prop_bytestring_list(props: &InterfaceProperties, key: &str) -> Vec<Vec<u8>> {
    let Some(array) = props
        .get(key)
        .and_then(|value| value.downcast_ref::<Array<'_>>().ok())
    else {
        return Vec::new();
    };
    array
        .iter()
        .filter_map(|item| {
            let bytes = item.downcast_ref::<Array<'_>>().ok()?;
            bytes
                .iter()
                .map(|byte| byte.downcast_ref::<u8>())
                .collect::<Result<Vec<u8>, _>>()
                .ok()
        })
        .collect()
}

struct DriveLabelParts {
    vendor: String,
    model: String,
}

fn storage_device_label(
    hint_name: String,
    id_label: String,
    drive: Option<DriveLabelParts>,
    device_path: Option<&Path>,
    filesystem_type: &str,
) -> String {
    first_non_empty([
        hint_name,
        id_label,
        drive
            .map(|drive| [drive.vendor, drive.model].join(" "))
            .unwrap_or_default(),
        device_path
            .and_then(Path::file_name)
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
        filesystem_type.to_owned(),
    ])
    .unwrap_or_else(|| "Storage Device".to_owned())
}

fn first_non_empty(values: impl IntoIterator<Item = String>) -> Option<String> {
    values
        .into_iter()
        .map(|value| value.trim().to_owned())
        .find(|value| !value.is_empty())
}

fn path_from_udisks_bytes(bytes: Vec<u8>) -> Option<PathBuf> {
    let bytes = trim_nul_bytes(bytes);
    if bytes.is_empty() {
        None
    } else {
        Some(PathBuf::from(OsString::from_vec(bytes)))
    }
}

fn trim_nul_bytes(mut bytes: Vec<u8>) -> Vec<u8> {
    if let Some(index) = bytes.iter().position(|byte| *byte == 0) {
        bytes.truncate(index);
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn udisks_byte_paths_ignore_trailing_nul() {
        let path = path_from_udisks_bytes(b"/run/media/user/DISK\0ignored".to_vec());

        assert_eq!(path, Some(PathBuf::from("/run/media/user/DISK")));
    }

    #[test]
    fn label_prefers_hint_then_filesystem_label_then_drive_then_path() {
        let label = storage_device_label(
            "".to_owned(),
            "Photos".to_owned(),
            Some(DriveLabelParts {
                vendor: "Vendor".to_owned(),
                model: "Model".to_owned(),
            }),
            Some(Path::new("/dev/sdb1")),
            "vfat",
        );

        assert_eq!(label, "Photos");
    }

    #[test]
    fn label_falls_back_to_device_path() {
        let label = storage_device_label(
            String::new(),
            String::new(),
            None,
            Some(Path::new("/dev/sdb1")),
            "vfat",
        );

        assert_eq!(label, "sdb1");
    }

    #[test]
    fn provider_merge_keeps_both_successful_sources() {
        let local = StorageDevice {
            id: StorageDeviceId::UdisksObject("disk".to_owned()),
            label: "Disk".to_owned(),
            device_path: Some(PathBuf::from("/dev/sdb1")),
            filesystem_type: "vfat".to_owned(),
            size_bytes: 1,
            mount_state: StorageDeviceMountState::Unmounted,
            access: StorageDeviceAccess::LocalFilesystem,
            is_removable: true,
            can_mount: true,
            can_unmount: false,
            can_eject: false,
            can_power_off: false,
            removal: None,
        };
        let portable = StorageDevice {
            id: StorageDeviceId::GvfsVolume("activation:mtp://phone/".to_owned()),
            label: "Phone".to_owned(),
            device_path: None,
            filesystem_type: "GVfs".to_owned(),
            size_bytes: 0,
            mount_state: StorageDeviceMountState::Unmounted,
            access: StorageDeviceAccess::RemoteFilesystem,
            is_removable: true,
            can_mount: true,
            can_unmount: false,
            can_eject: true,
            can_power_off: false,
            removal: Some(StorageDeviceRemoval::Eject),
        };

        let snapshot = merge_storage_device_results(Ok(vec![local]), Ok(vec![portable]), vec![]);

        assert_eq!(snapshot.devices.len(), 2);
        assert!(snapshot.provider_failures.is_empty());
    }

    #[test]
    fn provider_merge_keeps_successful_devices_when_other_provider_fails() {
        let device = StorageDevice {
            id: StorageDeviceId::UdisksObject("disk".to_owned()),
            label: "Disk".to_owned(),
            device_path: Some(PathBuf::from("/dev/sdb1")),
            filesystem_type: "vfat".to_owned(),
            size_bytes: 1,
            mount_state: StorageDeviceMountState::Unmounted,
            access: StorageDeviceAccess::LocalFilesystem,
            is_removable: true,
            can_mount: true,
            can_unmount: false,
            can_eject: false,
            can_power_off: false,
            removal: None,
        };
        let snapshot = merge_storage_device_results(
            Ok(vec![device]),
            Err("GVfs backend unavailable".to_owned()),
            vec![],
        );

        assert_eq!(snapshot.devices.len(), 1);
        assert_eq!(snapshot.provider_failures.len(), 1);
        assert_eq!(
            snapshot.provider_failures[0].provider,
            StorageDeviceProvider::Gvfs
        );
    }

    #[test]
    fn provider_merge_keeps_both_provider_failures() {
        let snapshot = merge_storage_device_results(
            Err("UDisks unavailable".to_owned()),
            Err("GVfs unavailable".to_owned()),
            vec![],
        );

        assert!(snapshot.devices.is_empty());
        assert_eq!(snapshot.provider_failures.len(), 2);
    }

    #[tokio::test]
    async fn slow_gvfs_device_load_times_out_and_reports_provider_failure() {
        let mut deferred = false;
        let outcome = load_gvfs_storage_devices_with_timeout(
            Duration::from_millis(20),
            true,
            std::future::pending(),
            || deferred = true,
        )
        .await;
        assert!(
            outcome.is_err(),
            "timeout must be surfaced instead of silently returning an empty list"
        );
        assert!(
            deferred,
            "cold-start timeout during initialization should schedule a deferred refresh"
        );

        let local = StorageDevice {
            id: StorageDeviceId::new("/org/freedesktop/UDisks2/block_devices/sda1"),
            label: "Backup".to_owned(),
            device_path: Some(PathBuf::from("/dev/sda1")),
            filesystem_type: "ext4".to_owned(),
            size_bytes: 1_000,
            mount_state: StorageDeviceMountState::Mounted(vec![PathBuf::from("/run/media/backup")]),
            access: StorageDeviceAccess::LocalFilesystem,
            is_removable: true,
            can_mount: false,
            can_unmount: true,
            can_eject: false,
            can_power_off: false,
            removal: None,
        };
        let snapshot = merge_storage_device_results(Ok(vec![local.clone()]), outcome, Vec::new());
        assert_eq!(snapshot.devices, vec![local]);
        assert_eq!(snapshot.provider_failures.len(), 1);
        assert_eq!(
            snapshot.provider_failures[0].provider,
            StorageDeviceProvider::Gvfs
        );

        let mut ready_timeout_deferred = false;
        let ready_timeout = load_gvfs_storage_devices_with_timeout(
            Duration::from_millis(20),
            false,
            std::future::pending(),
            || ready_timeout_deferred = true,
        )
        .await;
        assert!(ready_timeout.is_err());
        assert!(
            !ready_timeout_deferred,
            "timeout after initialization is already ready must not schedule auto-retry"
        );

        let mut error_deferred = false;
        let failed = load_gvfs_storage_devices_with_timeout(
            Duration::from_millis(200),
            true,
            async { Err(gvfs_devices::GvfsDeviceError::ActionUnavailable("test")) },
            || error_deferred = true,
        )
        .await;
        assert!(failed.is_err());
        assert!(!error_deferred);
    }

    fn iface_name(name: &str) -> OwnedInterfaceName {
        OwnedInterfaceName::try_from(name).unwrap()
    }

    fn obj_path(path: &str) -> OwnedObjectPath {
        OwnedObjectPath::try_from(path).unwrap()
    }

    fn owned_bytes(bytes: &[u8]) -> OwnedValue {
        OwnedValue::try_from(udisks2::zbus::zvariant::Value::from(bytes.to_vec())).unwrap()
    }

    fn owned_path(path: &OwnedObjectPath) -> OwnedValue {
        OwnedValue::try_from(udisks2::zbus::zvariant::Value::from(path.as_ref())).unwrap()
    }

    fn test_user() -> DesktopUserContext {
        DesktopUserContext {
            home_dir: PathBuf::from("/home/alarm"),
            user_name: "alarm".to_owned(),
            uid: Some(1000),
        }
    }

    #[test]
    fn managed_objects_snapshot_parses_usb_loop_encrypted_and_fstab_without_extra_rpcs() {
        let mut objects: ManagedObjects = HashMap::new();

        // 1. Removable USB drive + mounted partition
        let drive_path = obj_path("/org/freedesktop/UDisks2/drives/USB_STICK");
        let mut drive_props = InterfaceProperties::new();
        drive_props.insert("Removable".into(), OwnedValue::from(true));
        drive_props.insert("ConnectionBus".into(), OwnedValue::from(Str::from("usb")));
        drive_props.insert("CanPowerOff".into(), OwnedValue::from(true));
        drive_props.insert("Ejectable".into(), OwnedValue::from(false));
        drive_props.insert("Vendor".into(), OwnedValue::from(Str::from("SanDisk")));
        drive_props.insert("Model".into(), OwnedValue::from(Str::from("Ultra")));
        objects.insert(
            drive_path.clone(),
            HashMap::from([(iface_name(DRIVE_INTERFACE), drive_props)]),
        );

        let usb_path = obj_path("/org/freedesktop/UDisks2/block_devices/sdb1");
        let mut usb_block = InterfaceProperties::new();
        usb_block.insert("HintIgnore".into(), OwnedValue::from(false));
        usb_block.insert("Drive".into(), owned_path(&drive_path));
        usb_block.insert("PreferredDevice".into(), owned_bytes(b"/dev/sdb1\0"));
        usb_block.insert("IdType".into(), OwnedValue::from(Str::from("exfat")));
        usb_block.insert("IdLabel".into(), OwnedValue::from(Str::from("MY_USB")));
        usb_block.insert("Size".into(), OwnedValue::from(64_000_000_000u64));
        let mut usb_fs = InterfaceProperties::new();
        usb_fs.insert(
            "MountPoints".into(),
            OwnedValue::try_from(udisks2::zbus::zvariant::Value::from(vec![
                b"/run/media/alarm/MY_USB\0".to_vec(),
            ]))
            .unwrap(),
        );
        objects.insert(
            usb_path.clone(),
            HashMap::from([
                (iface_name(BLOCK_INTERFACE), usb_block),
                (iface_name(FILESYSTEM_INTERFACE), usb_fs),
            ]),
        );

        // 2. Loop device set up by another non-root user -> hidden
        let loop_path = obj_path("/org/freedesktop/UDisks2/block_devices/loop11");
        let mut loop_block = InterfaceProperties::new();
        loop_block.insert("HintIgnore".into(), OwnedValue::from(false));
        loop_block.insert("Drive".into(), owned_path(&obj_path("/")));
        loop_block.insert("IdType".into(), OwnedValue::from(Str::from("ext4")));
        let mut loop_iface = InterfaceProperties::new();
        loop_iface.insert("SetupByUID".into(), OwnedValue::from(1001u32));
        objects.insert(
            loop_path,
            HashMap::from([
                (iface_name(BLOCK_INTERFACE), loop_block),
                (iface_name(FILESYSTEM_INTERFACE), InterfaceProperties::new()),
                (iface_name(LOOP_INTERFACE), loop_iface),
            ]),
        );

        // 2b. HintIgnore=true system partition -> hidden
        let ignored_path = obj_path("/org/freedesktop/UDisks2/block_devices/sda30");
        let mut ignored_block = InterfaceProperties::new();
        ignored_block.insert("HintIgnore".into(), OwnedValue::from(true));
        ignored_block.insert("Drive".into(), owned_path(&obj_path("/")));
        objects.insert(
            ignored_path,
            HashMap::from([
                (iface_name(BLOCK_INTERFACE), ignored_block),
                (iface_name(FILESYSTEM_INTERFACE), InterfaceProperties::new()),
            ]),
        );

        // 3. System partition under /mnt with fstab x-gvfs-show -> visible
        let fstab_path = obj_path("/org/freedesktop/UDisks2/block_devices/nvme0n1p3");
        let mut fstab_block = InterfaceProperties::new();
        fstab_block.insert("HintIgnore".into(), OwnedValue::from(false));
        fstab_block.insert("Drive".into(), owned_path(&obj_path("/")));
        fstab_block.insert("Device".into(), owned_bytes(b"/dev/nvme0n1p3\0"));
        fstab_block.insert("IdType".into(), OwnedValue::from(Str::from("ext4")));
        fstab_block.insert("IdLabel".into(), OwnedValue::from(Str::from("Data")));
        let mut fstab_row: HashMap<String, OwnedValue> = HashMap::new();
        fstab_row.insert("dir".into(), owned_bytes(b"/mnt/data\0"));
        fstab_row.insert("opts".into(), owned_bytes(b"defaults,x-gvfs-show\0"));
        fstab_block.insert(
            "Configuration".into(),
            OwnedValue::try_from(udisks2::zbus::zvariant::Value::from(vec![(
                "fstab".to_owned(),
                fstab_row,
            )]))
            .unwrap(),
        );
        let mut fstab_fs = InterfaceProperties::new();
        fstab_fs.insert(
            "MountPoints".into(),
            OwnedValue::try_from(udisks2::zbus::zvariant::Value::from(vec![
                b"/mnt/data\0".to_vec(),
            ]))
            .unwrap(),
        );
        objects.insert(
            fstab_path.clone(),
            HashMap::from([
                (iface_name(BLOCK_INTERFACE), fstab_block),
                (iface_name(FILESYSTEM_INTERFACE), fstab_fs),
            ]),
        );

        // 4. Unlocked encrypted partition + cleartext filesystem
        let enc_path = obj_path("/org/freedesktop/UDisks2/block_devices/sdc1");
        let clear_path = obj_path("/org/freedesktop/UDisks2/block_devices/dm_2d0");
        let mut enc_block = InterfaceProperties::new();
        enc_block.insert("HintIgnore".into(), OwnedValue::from(false));
        enc_block.insert("Drive".into(), owned_path(&drive_path));
        enc_block.insert("Device".into(), owned_bytes(b"/dev/sdc1\0"));
        let mut enc_iface = InterfaceProperties::new();
        enc_iface.insert("CleartextDevice".into(), owned_path(&clear_path));
        objects.insert(
            enc_path.clone(),
            HashMap::from([
                (iface_name(BLOCK_INTERFACE), enc_block),
                (iface_name("org.freedesktop.UDisks2.Encrypted"), enc_iface),
            ]),
        );

        let mut clear_block = InterfaceProperties::new();
        clear_block.insert("HintIgnore".into(), OwnedValue::from(false));
        clear_block.insert("CryptoBackingDevice".into(), owned_path(&enc_path));
        clear_block.insert("IdType".into(), OwnedValue::from(Str::from("btrfs")));
        clear_block.insert("IdLabel".into(), OwnedValue::from(Str::from("Vault")));
        clear_block.insert("Size".into(), OwnedValue::from(128u64));
        let mut clear_fs = InterfaceProperties::new();
        clear_fs.insert(
            "MountPoints".into(),
            OwnedValue::try_from(udisks2::zbus::zvariant::Value::from(vec![
                b"/run/media/alarm/Vault\0".to_vec(),
            ]))
            .unwrap(),
        );
        objects.insert(
            clear_path,
            HashMap::from([
                (iface_name(BLOCK_INTERFACE), clear_block),
                (iface_name(FILESYSTEM_INTERFACE), clear_fs),
            ]),
        );

        let devices = storage_devices_from_managed_objects(&objects, &test_user());
        assert_eq!(devices.len(), 3);
        assert_eq!(devices[0].label, "Data");
        assert_eq!(
            devices[0].mount_state,
            StorageDeviceMountState::Mounted(vec![PathBuf::from("/mnt/data")])
        );

        assert_eq!(devices[1].label, "MY_USB");
        assert!(devices[1].is_removable);
        assert!(devices[1].can_power_off);
        assert_eq!(devices[1].removal, Some(StorageDeviceRemoval::SafelyRemove));
        assert_eq!(devices[1].device_path, Some(PathBuf::from("/dev/sdb1")));
        assert_eq!(devices[1].filesystem_type, "exfat");
        assert_eq!(devices[1].size_bytes, 64_000_000_000);

        assert_eq!(
            devices[2].id,
            StorageDeviceId::UdisksObject(enc_path.to_string())
        );
        assert_eq!(devices[2].label, "Vault");
        assert_eq!(devices[2].filesystem_type, "btrfs");
        assert!(devices[2].is_removable);
    }
}
