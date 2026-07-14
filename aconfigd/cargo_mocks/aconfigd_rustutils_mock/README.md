# rustutils Mock

This directory contains a mock for the Android `rustutils` crate.

The real `rustutils` crate resides in `system/librustutils/rustutils`. However,
it restricts its `android` module (which contains `system_properties`) strictly
behind a `#[cfg(target_os = "android")]` feature flag.

Because `cargo t` runs on the host (Linux) and not on Android, compiling
against the real `rustutils` crate results in type errors because the `android`
module does not exist during compilation.

This mock provides a simple implementation of
`rustutils::android::system_properties` returning default values so that
`aconfigd` can be successfully built and tested on the host using `cargo`.
