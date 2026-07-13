mod auto_generated {
    include!(concat!(env!("OUT_DIR"), "/aflags_proto/mod.rs"));
}

pub use auto_generated::aflags::Flag as ProtoFlag;
pub use auto_generated::aflags::FlagList as ProtoFlagList;
pub use auto_generated::aflags::FlagPermission as ProtoFlagPermission;
pub use auto_generated::aflags::FlagStorageBackend as ProtoFlagStorageBackend;
pub use auto_generated::aflags::FlagType as ProtoFlagType;
pub use auto_generated::aflags::ValuePickedFrom as ProtoValuePickedFrom;
