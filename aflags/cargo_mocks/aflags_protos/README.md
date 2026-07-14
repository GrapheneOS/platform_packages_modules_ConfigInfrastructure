# aflags_protos Mock

This crate provides a local implementation of the `aflags_protos` dependency
for `cargo` development.

In the standard Android build, Soong automatically compiles `aflags.proto` into
a Rust library. Since Cargo cannot automatically resolve Soong-generated
modules, this mock uses a custom `build.rs` script and the `protobuf-codegen`
crate to dynamically generate the Rust protobuf structs from `aflags.proto`
during `cargo build` so that `aflags` can compile natively.
