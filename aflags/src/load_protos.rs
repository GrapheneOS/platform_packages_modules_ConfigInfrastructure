use crate::{flag_value_from_str, VALUE_DISABLED, VALUE_ENABLED};
use crate::{Flag, FlagPermission, FlagStorageBackend, FlagType, ValuePickedFrom};
use aconfig_protos::ProtoFlagPermission as ProtoPermission;
use aconfig_protos::ProtoFlagPurpose;
use aconfig_protos::ProtoFlagState as ProtoState;
use aconfig_protos::ProtoFlagStorageBackend;
use aconfig_protos::ProtoFlagType as ProtoType;
use aconfig_protos::ProtoParsedFlag;
use aconfig_protos::ProtoParsedFlags;
use anyhow::Result;
use std::fs;
use std::path::Path;

// TODO(b/329875578): use container field directly instead of inferring.
fn infer_container(path: &Path) -> String {
    let path_str = path.to_string_lossy();
    path_str
        .strip_prefix("/apex/")
        .or_else(|| path_str.strip_prefix('/'))
        .unwrap_or(&path_str)
        .strip_suffix("/etc/aconfig_flags.pb")
        .unwrap_or(&path_str)
        .to_string()
}

fn convert_parsed_flag(path: &Path, flag: &ProtoParsedFlag) -> Flag {
    let namespace = flag.namespace().to_string();
    let package = flag.package().to_string();
    let name = flag.name().to_string();

    let flag_type = match flag.type_() {
        ProtoType::FLAG_TYPE_BOOLEAN => FlagType::FLAG_TYPE_BOOLEAN,
        ProtoType::FLAG_TYPE_INTEGER => FlagType::FLAG_TYPE_INTEGER,
        ProtoType::FLAG_TYPE_UNSPECIFIED => FlagType::FLAG_TYPE_UNSPECIFIED,
    };

    let value = match flag_type {
        FlagType::FLAG_TYPE_BOOLEAN | FlagType::FLAG_TYPE_UNSPECIFIED => match flag.state() {
            ProtoState::ENABLED => VALUE_ENABLED.to_string(),
            ProtoState::DISABLED => VALUE_DISABLED.to_string(),
        },
        FlagType::FLAG_TYPE_INTEGER => flag.value_int().to_string(),
    };

    let permission = match flag.permission() {
        ProtoPermission::READ_ONLY => FlagPermission::FLAG_PERMISSION_READ_ONLY,
        ProtoPermission::READ_WRITE => FlagPermission::FLAG_PERMISSION_READ_WRITE,
    };

    let storage_backend = match flag.metadata.storage() {
        ProtoFlagStorageBackend::NONE => FlagStorageBackend::FLAG_STORAGE_BACKEND_NONE,
        ProtoFlagStorageBackend::ACONFIGD => FlagStorageBackend::FLAG_STORAGE_BACKEND_ACONFIGD,
        ProtoFlagStorageBackend::DEVICE_CONFIG => {
            FlagStorageBackend::FLAG_STORAGE_BACKEND_DEVICE_CONFIG
        }
        ProtoFlagStorageBackend::UNSPECIFIED => {
            FlagStorageBackend::FLAG_STORAGE_BACKEND_UNSPECIFIED
        }
    };

    let is_group_flag = flag.metadata.purpose() == ProtoFlagPurpose::PURPOSE_FLAG_GROUP;
    let grouped_by = flag
        .group_info
        .as_ref()
        .and_then(|gi| gi.group.as_ref())
        .map(|gr| format!("{}.{}", gr.package(), gr.name()));

    let mut f = Flag::new();
    f.set_namespace(namespace);
    f.set_package(package);
    f.set_name(name);
    f.set_container(infer_container(path));
    f.set_value(flag_value_from_str(&value));
    f.set_permission(permission);
    f.set_value_picked_from(ValuePickedFrom::VALUE_PICKED_FROM_DEFAULT);
    f.set_storage_backend(storage_backend);
    f.set_type(flag_type);
    f.set_is_group_flag(is_group_flag);
    if let Some(target) = grouped_by {
        f.set_grouped_by(target);
    }
    f
}

pub(crate) fn load() -> Result<Vec<Flag>> {
    let mut result = Vec::new();

    let paths = aconfig_device_paths::parsed_flags_proto_paths()?;
    for path in paths {
        let Ok(bytes) = fs::read(&path) else {
            eprintln!("warning: failed to read {path:?}");
            continue;
        };
        let parsed_flags: ProtoParsedFlags = protobuf::Message::parse_from_bytes(&bytes)?;
        for flag in parsed_flags.parsed_flag {
            // TODO(b/334954748): enforce one-container-per-flag invariant.
            result.push(convert_parsed_flag(&path, &flag));
        }
    }
    Ok(result)
}

pub(crate) fn list_containers() -> Result<Vec<String>> {
    Ok(aconfig_device_paths::parsed_flags_proto_paths()?
        .into_iter()
        .map(|p| infer_container(&p))
        .collect())
}
