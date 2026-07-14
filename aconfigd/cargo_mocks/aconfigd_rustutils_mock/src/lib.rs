pub mod android {
    pub mod system_properties {
        #[derive(Debug)]
        pub struct PropertyWatcherError;

        pub fn read(_name: &str) -> Result<Option<String>, PropertyWatcherError> {
            Ok(Some(String::from("mock_value")))
        }

        pub fn write(_name: &str, _value: &str) -> Result<(), PropertyWatcherError> {
            Ok(())
        }
    }

    pub mod sockets {
        use std::os::unix::io::{FromRawFd, OwnedFd};

        pub fn android_get_control_socket(_name: &str) -> Result<OwnedFd, std::io::Error> {
            let file = std::fs::File::open("/dev/null")?;
            Ok(file.into())
        }
    }
}
