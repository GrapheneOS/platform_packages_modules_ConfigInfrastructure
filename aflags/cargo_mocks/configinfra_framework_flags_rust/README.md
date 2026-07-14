# configinfra_framework_flags_rust Mock

This crate provides a mock implementation of the Android
`configinfra_framework_flags_rust` dependency for local `cargo` development.

Specifically, this mocks the framework-level feature flags (like
`aflags_debug_improvements()` and `aflags_list_proto()`). It provides stubbed
boolean returns (`false`) so that the `aflags` CLI tool can bypass these
framework-level flag checks and successfully compile and execute its unit tests
locally.
