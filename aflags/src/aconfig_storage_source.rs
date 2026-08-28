use crate::load_protos;
use crate::{flag_qualified_name, flag_value_from_str};
use crate::{Flag, FlagPermission, FlagSource, FlagStorageBackend, ValuePickedFrom};
use aconfigd_protos::{
    ProtoFlagOverrideMessage, ProtoFlagOverrideType, ProtoFlagQueryReturnMessage,
    ProtoListStorageMessage, ProtoListStorageMessageMsg, ProtoRemoveLocalOverrideMessage,
    ProtoRemoveOverrideType, ProtoStorageRequestMessage, ProtoStorageRequestMessageMsg,
    ProtoStorageRequestMessages, ProtoStorageReturnMessage, ProtoStorageReturnMessageMsg,
    ProtoStorageReturnMessages,
};
use anyhow::anyhow;
use anyhow::Result;
use protobuf::Message;
use protobuf::SpecialFields;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;

pub struct AconfigStorageSource {}

static ACONFIGD_SYSTEM_SOCKET_NAME: &str = "/dev/socket/aconfigd_system";
static ACONFIGD_MAINLINE_SOCKET_NAME: &str = "/dev/socket/aconfigd_mainline";

enum AconfigdSocket {
    System,
    Mainline,
}

impl AconfigdSocket {
    pub fn name(&self) -> &str {
        match self {
            AconfigdSocket::System => ACONFIGD_SYSTEM_SOCKET_NAME,
            AconfigdSocket::Mainline => ACONFIGD_MAINLINE_SOCKET_NAME,
        }
    }
}

fn convert(msg: ProtoFlagQueryReturnMessage, containers: &HashMap<String, String>) -> Result<Flag> {
    let value = flag_value_from_str(
        msg.boot_flag_value
            .as_deref()
            .ok_or(anyhow!("no boot flag value for {:?}", msg.flag_name))?,
    );

    let value_picked_from = if msg.has_group_override.unwrap_or(false) {
        ValuePickedFrom::VALUE_PICKED_FROM_GROUP
    } else if msg.has_boot_local_override.unwrap_or(false) {
        ValuePickedFrom::VALUE_PICKED_FROM_LOCAL
    } else if msg.boot_flag_value == msg.default_flag_value {
        ValuePickedFrom::VALUE_PICKED_FROM_DEFAULT
    } else {
        ValuePickedFrom::VALUE_PICKED_FROM_SERVER
    };

    let staged_value = if msg.has_local_override.unwrap_or(false) {
        // If a local override is staged, display it.
        if msg.boot_flag_value == msg.local_flag_value {
            None
        } else {
            Some(flag_value_from_str(
                msg.local_flag_value.as_deref().ok_or(anyhow!("no local flag value"))?,
            ))
        }
    } else {
        // Otherwise, display if we're flipping to the default, or a server value.
        let boot_value = msg.boot_flag_value.as_deref().unwrap_or_default();
        let server_value = msg.server_flag_value.as_deref().unwrap_or_default();
        let default_value = msg.default_flag_value.as_deref().unwrap_or_default();

        if boot_value != server_value && !server_value.is_empty() {
            Some(flag_value_from_str(server_value))
        } else if msg.has_boot_local_override.unwrap_or(false) && boot_value != default_value {
            Some(flag_value_from_str(default_value))
        } else {
            None
        }
    };

    let permission = match msg.is_readwrite {
        Some(is_readwrite) => {
            if is_readwrite {
                FlagPermission::FLAG_PERMISSION_READ_WRITE
            } else {
                FlagPermission::FLAG_PERMISSION_READ_ONLY
            }
        }
        None => return Err(anyhow!("missing permission")),
    };

    let name = msg.flag_name.ok_or(anyhow!("missing flag name"))?;
    let package = msg.package_name.ok_or(anyhow!("missing package name"))?;
    let qualified_name = format!("{package}.{name}");
    let mut f = Flag::new();
    f.set_name(name);
    f.set_package(package);
    f.set_value(value);
    f.set_permission(permission);
    f.set_value_picked_from(value_picked_from);
    if let Some(v) = staged_value {
        f.set_staged_value(v);
    }
    f.set_container(
        containers.get(&qualified_name).cloned().unwrap_or_else(|| "<no container>".to_string()),
    );
    // TODO: remove once DeviceConfig is not in the CLI.
    f.set_namespace("-".to_string());
    f.set_storage_backend(FlagStorageBackend::FLAG_STORAGE_BACKEND_UNSPECIFIED);
    f.set_is_group_flag(msg.is_group_flag.unwrap_or(false));
    if let Some(ref gb) = msg.grouped_by {
        if !gb.is_empty() {
            f.set_grouped_by(gb.clone());
        }
    }
    Ok(f)
}

fn write_socket_messages(
    socket: AconfigdSocket,
    messages: ProtoStorageRequestMessages,
) -> Result<ProtoStorageReturnMessages> {
    let mut socket = UnixStream::connect(socket.name())?;

    let message_buffer = messages.write_to_bytes()?;
    let mut message_length_buffer: [u8; 4] = [0; 4];
    let message_size = &message_buffer.len();
    message_length_buffer[0] = (message_size >> 24) as u8;
    message_length_buffer[1] = (message_size >> 16) as u8;
    message_length_buffer[2] = (message_size >> 8) as u8;
    message_length_buffer[3] = *message_size as u8;
    socket.write_all(&message_length_buffer)?;
    socket.write_all(&message_buffer)?;
    socket.shutdown(Shutdown::Write)?;

    let mut response_length_buffer: [u8; 4] = [0; 4];
    socket.read_exact(&mut response_length_buffer)?;
    let response_length = u32::from_be_bytes(response_length_buffer) as usize;
    let mut response_buffer = vec![0; response_length];
    socket.read_exact(&mut response_buffer)?;

    let response: ProtoStorageReturnMessages =
        protobuf::Message::parse_from_bytes(&response_buffer)?;

    Ok(response)
}

fn send_list_flags_command(socket: AconfigdSocket) -> Result<Vec<ProtoFlagQueryReturnMessage>> {
    let messages = ProtoStorageRequestMessages {
        msgs: vec![ProtoStorageRequestMessage {
            msg: Some(ProtoStorageRequestMessageMsg::ListStorageMessage(ProtoListStorageMessage {
                msg: Some(ProtoListStorageMessageMsg::All(true)),
                special_fields: SpecialFields::new(),
            })),
            special_fields: SpecialFields::new(),
        }],
        special_fields: SpecialFields::new(),
    };

    let response = write_socket_messages(socket, messages)?;
    match response.msgs.as_slice() {
        [ProtoStorageReturnMessage {
            msg: Some(ProtoStorageReturnMessageMsg::ListStorageMessage(list_storage_message)),
            ..
        }] => Ok(list_storage_message.flags.clone()),
        _ => Err(anyhow!("unexpected response from aconfigd")),
    }
}

fn check_response_for_error(response: &ProtoStorageReturnMessages) -> Result<()> {
    for msg in &response.msgs {
        if let Some(ProtoStorageReturnMessageMsg::ErrorMessage(err)) = &msg.msg {
            return Err(anyhow!("aconfigd error: {err}"));
        }
    }
    Ok(())
}

fn send_override_command(
    socket: AconfigdSocket,
    package_name: &str,
    flag_name: &str,
    value: &str,
    immediate: bool,
) -> Result<()> {
    let override_type = if immediate {
        ProtoFlagOverrideType::LOCAL_IMMEDIATE
    } else {
        ProtoFlagOverrideType::LOCAL_ON_REBOOT
    };

    let messages = ProtoStorageRequestMessages {
        msgs: vec![ProtoStorageRequestMessage {
            msg: Some(ProtoStorageRequestMessageMsg::FlagOverrideMessage(
                ProtoFlagOverrideMessage {
                    package_name: Some(package_name.to_string()),
                    flag_name: Some(flag_name.to_string()),
                    flag_value: Some(value.to_string()),
                    override_type: Some(override_type.into()),
                    special_fields: SpecialFields::new(),
                },
            )),
            special_fields: SpecialFields::new(),
        }],
        special_fields: SpecialFields::new(),
    };

    let response = write_socket_messages(socket, messages)?;
    check_response_for_error(&response)?;
    Ok(())
}

fn send_unset_command(
    socket: AconfigdSocket,
    package_name: &str,
    flag_name: &str,
    immediate: bool,
) -> Result<()> {
    let removal_type = if immediate {
        ProtoRemoveOverrideType::REMOVE_LOCAL_IMMEDIATE
    } else {
        ProtoRemoveOverrideType::REMOVE_LOCAL_ON_REBOOT
    };

    let messages = ProtoStorageRequestMessages {
        msgs: vec![ProtoStorageRequestMessage {
            msg: Some(ProtoStorageRequestMessageMsg::RemoveLocalOverrideMessage(
                ProtoRemoveLocalOverrideMessage {
                    package_name: Some(package_name.to_string()),
                    flag_name: Some(flag_name.to_string()),
                    remove_all: Some(false),
                    remove_override_type: Some(removal_type.into()),
                    special_fields: SpecialFields::new(),
                },
            )),
            special_fields: SpecialFields::new(),
        }],
        special_fields: SpecialFields::new(),
    };

    let response = write_socket_messages(socket, messages)?;
    for msg in &response.msgs {
        if let Some(ProtoStorageReturnMessageMsg::ErrorMessage(err)) = &msg.msg {
            if err.contains("FlagHasNoLocalOverride") || err.contains("has no local override") {
                continue;
            }
            return Err(anyhow!("aconfigd error: {err}"));
        }
    }
    Ok(())
}

impl FlagSource for AconfigStorageSource {
    fn list_flags(&self) -> Result<Vec<Flag>> {
        let flag_defaults = load_protos::load()?;
        let system_messages = send_list_flags_command(AconfigdSocket::System);
        let mainline_messages = send_list_flags_command(AconfigdSocket::Mainline);

        if configinfra_framework_flags_rust::aflags_debug_improvements() {
            if let Err(ref err) = system_messages {
                log::warn!("failed to read from system socket: {err}");
            }
            if let Err(ref err) = mainline_messages {
                log::warn!("failed to read from mainline socket: {err}");
            }
        }

        let mut all_messages = vec![];
        if let Ok(system_messages) = system_messages {
            all_messages.extend_from_slice(&system_messages);
        }
        if let Ok(mainline_messages) = mainline_messages {
            all_messages.extend_from_slice(&mainline_messages);
        }

        let container_map: HashMap<String, String> = flag_defaults
            .clone()
            .into_iter()
            .map(|default| (flag_qualified_name(&default), default.container().to_string()))
            .collect();
        let socket_flags: Vec<Result<Flag>> = all_messages
            .into_iter()
            .map(|query_message| convert(query_message.clone(), &container_map))
            .collect();
        let socket_flags = socket_flags.into_iter().collect::<Result<Vec<Flag>>>()?;

        if configinfra_framework_flags_rust::aflags_debug_improvements() {
            let proto_flag_names: HashSet<String> =
                flag_defaults.iter().map(flag_qualified_name).collect();
            let socket_flag_names: HashSet<String> =
                socket_flags.iter().map(flag_qualified_name).collect();

            for name in socket_flag_names.difference(&proto_flag_names) {
                log::warn!("Discrepancy: Flag {name} is present in aconfig storage (socket) but missing from proto defaults");
            }

            for name in proto_flag_names.difference(&socket_flag_names) {
                log::warn!("Discrepancy: Flag {name} is present in proto defaults but missing from aconfig storage (socket)");
            }
        }

        // Load the defaults from the on-device protos.
        // If the sockets are unavailable, just display the proto defaults.
        let mut flags = flag_defaults.clone();
        let name_to_socket_flag: HashMap<String, Flag> =
            socket_flags.into_iter().map(|p| (flag_qualified_name(&p), p)).collect();
        flags.iter_mut().for_each(|flag| {
            if let Some(socket_flag) = name_to_socket_flag.get(&flag_qualified_name(flag)) {
                // socket flags do not contain storage backend and namespace  information,
                // copy these fields and assign back
                let namespace = flag.namespace().to_string();
                let storage_backend = flag.storage_backend();
                *flag = socket_flag.clone();
                flag.set_storage_backend(storage_backend);
                flag.set_namespace(namespace);
            }
        });

        Ok(flags)
    }

    fn override_flag(
        &self,
        _namespace: &str,
        qualified_name: &str,
        value: &str,
        immediate: bool,
    ) -> Result<()> {
        let (package, flag_name) = if let Some(last_dot_index) = qualified_name.rfind('.') {
            (&qualified_name[..last_dot_index], &qualified_name[last_dot_index + 1..])
        } else {
            return Err(anyhow!(format!("invalid flag name: {qualified_name}")));
        };

        let system_res =
            send_override_command(AconfigdSocket::System, package, flag_name, value, immediate);
        let mainline_res =
            send_override_command(AconfigdSocket::Mainline, package, flag_name, value, immediate);

        if configinfra_framework_flags_rust::aflags_debug_improvements() {
            if let Err(ref err) = system_res {
                log::warn!("failed to override flag on system socket: {err}");
            }
            if let Err(ref err) = mainline_res {
                log::warn!("failed to override flag on mainline socket: {err}");
            }
        }

        match (system_res, mainline_res) {
            (Err(system_err), Err(mainline_err)) => Err(anyhow!(
                "failed to override flag on both sockets: system: {system_err}, mainline: {mainline_err}"
            )),
            _ => Ok(()),
        }
    }

    fn unset_flag(&self, _namespace: &str, qualified_name: &str, immediate: bool) -> Result<()> {
        let (package, flag_name) = if let Some(last_dot_index) = qualified_name.rfind('.') {
            (&qualified_name[..last_dot_index], &qualified_name[last_dot_index + 1..])
        } else {
            return Err(anyhow!(format!("invalid flag name: {qualified_name}")));
        };

        let system_res = send_unset_command(AconfigdSocket::System, package, flag_name, immediate);
        let mainline_res =
            send_unset_command(AconfigdSocket::Mainline, package, flag_name, immediate);

        if configinfra_framework_flags_rust::aflags_debug_improvements() {
            if let Err(ref err) = system_res {
                log::warn!("failed to unset flag on system socket: {err}");
            }
            if let Err(ref err) = mainline_res {
                log::warn!("failed to unset flag on mainline socket: {err}");
            }
        }

        match (system_res, mainline_res) {
            (Err(system_err), Err(mainline_err)) => Err(anyhow!(
                "failed to unset flag on both sockets: system: {system_err}, mainline: {mainline_err}"
            )),
            _ => Ok(()),
        }
    }
}
