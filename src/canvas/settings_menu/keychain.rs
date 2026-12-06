#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Status {
    Missing,
    Saved,
    #[default]
    Unavailable,
}

#[cfg(target_os = "macos")]
mod platform {
    use security_framework::{
        item::{ItemClass, ItemSearchOptions},
        passwords::{
            PasswordOptions, delete_generic_password, generic_password, set_generic_password,
        },
    };
    use security_framework_sys::base::errSecItemNotFound;
    use zeroize::Zeroizing;

    use super::Status;

    const SERVICE: &str = "org.board.openai";
    const ACCOUNT: &str = "api-key";

    pub(in crate::canvas) fn read() -> Result<Option<Zeroizing<Vec<u8>>>, ()> {
        match generic_password(PasswordOptions::new_generic_password(SERVICE, ACCOUNT)) {
            Ok(key) => Ok(Some(Zeroizing::new(key))),
            Err(error) if error.code() == errSecItemNotFound => Ok(None),
            Err(_) => Err(()),
        }
    }

    pub(in crate::canvas::settings_menu) fn status() -> Status {
        // An existence check does not need to retrieve the password.
        match ItemSearchOptions::new()
            .class(ItemClass::generic_password())
            .service(SERVICE)
            .account(ACCOUNT)
            .load_attributes(true)
            .search()
        {
            Ok(_) => Status::Saved,
            Err(error) if error.code() == errSecItemNotFound => Status::Missing,
            Err(_) => Status::Unavailable,
        }
    }

    pub(in crate::canvas::settings_menu) fn save(key: &str) -> bool {
        set_generic_password(SERVICE, ACCOUNT, key.as_bytes()).is_ok()
    }

    pub(in crate::canvas::settings_menu) fn remove() -> bool {
        match delete_generic_password(SERVICE, ACCOUNT) {
            Ok(()) => true,
            Err(error) => error.code() == errSecItemNotFound,
        }
    }

    pub(in crate::canvas::settings_menu) const UNAVAILABLE: &str =
        "Could not access the macOS Keychain.";
}

#[cfg(not(target_os = "macos"))]
mod platform {
    use super::Status;
    use zeroize::Zeroizing;

    pub(in crate::canvas) fn read() -> Result<Option<Zeroizing<Vec<u8>>>, ()> {
        Ok(None)
    }

    pub(in crate::canvas::settings_menu) fn status() -> Status {
        Status::Unavailable
    }

    pub(in crate::canvas::settings_menu) fn save(_key: &str) -> bool {
        false
    }

    pub(in crate::canvas::settings_menu) fn remove() -> bool {
        false
    }

    pub(in crate::canvas::settings_menu) const UNAVAILABLE: &str =
        "API key storage is available on macOS.";
}

pub(in crate::canvas) use platform::read;
pub(super) use platform::{UNAVAILABLE, remove, save, status};
