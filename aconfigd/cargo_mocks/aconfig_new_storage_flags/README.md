# aconfig_new_storage_flags Mock

This crate provides a mock implementation of the Android
`aconfig_new_storage_flags` dependency for local `cargo` development.

Specifically, this mock simulates the Aconfig feature flags used by the device's
storage infrastructure. It exports functions like `detect_device_build_switch()`,
`writeback_unstaged_ota_flags()`, and `enable_bootloader_sync()`. All mocked
flags return `true` by default to ensure that local `cargo` tests can pass
cleanly without needing a real Android feature flag backend.
