use pico_vfs::{normalize_path, MAX_PATH_LEN};

use crate::io::ShellError;

/// Maximum number of user-defined shell variables stored concurrently.
pub const MAX_ENV_VARS: usize = 16;

/// Maximum byte length of a shell variable name.
pub const MAX_ENV_NAME: usize = 24;

/// Maximum byte length of a shell variable value.
pub const MAX_ENV_VALUE: usize = 96;

#[derive(Clone, Copy)]
struct EnvSlot {
    occupied: bool,
    name: [u8; MAX_ENV_NAME],
    name_len: u8,
    value: [u8; MAX_ENV_VALUE],
    value_len: u8,
}

impl EnvSlot {
    fn name_str(&self) -> &str {
        let slice = self.name.get(..usize::from(self.name_len)).unwrap_or(&[]);
        core::str::from_utf8(slice).unwrap_or("")
    }

    fn value_str(&self) -> &str {
        let slice = self.value.get(..usize::from(self.value_len)).unwrap_or(&[]);
        core::str::from_utf8(slice).unwrap_or("")
    }

    fn set_kv(&mut self, name: &str, value: &str) {
        self.occupied = true;
        self.name_len = name.len() as u8;
        for (dst, &src) in self.name.iter_mut().zip(name.as_bytes().iter()) {
            *dst = src;
        }
        self.value_len = value.len() as u8;
        for (dst, &src) in self.value.iter_mut().zip(value.as_bytes().iter()) {
            *dst = src;
        }
    }
}

/// Fixed-capacity shell environment store tracking `$?`, `cwd`, and `KEY=VALUE` variables.
pub struct EnvTable {
    slots: [EnvSlot; MAX_ENV_VARS],
    last_status: u8,
    cwd: [u8; MAX_PATH_LEN],
    cwd_len: usize,
}

impl Default for EnvTable {
    fn default() -> Self {
        Self::new()
    }
}

impl EnvTable {
    /// Creates an empty environment table with `$? = 0` and `cwd = "/"`.
    pub const fn new() -> Self {
        let mut cwd = [0u8; MAX_PATH_LEN];
        let [first, ..] = &mut cwd;
        *first = b'/';
        Self {
            slots: [EnvSlot {
                occupied: false,
                name: [0; MAX_ENV_NAME],
                name_len: 0,
                value: [0; MAX_ENV_VALUE],
                value_len: 0,
            }; MAX_ENV_VARS],
            last_status: 0,
            cwd,
            cwd_len: 1,
        }
    }

    /// Returns the most recent completed foreground exit status (`$?`).
    pub fn last_status(&self) -> u8 {
        self.last_status
    }

    /// Updates `$?` to `status`.
    pub fn set_last_status(&mut self, status: u8) {
        self.last_status = status;
    }

    /// Returns the current normalized working directory path.
    pub fn cwd(&self) -> &str {
        let slice = self.cwd.get(..self.cwd_len).unwrap_or(b"/");
        core::str::from_utf8(slice).unwrap_or("/")
    }

    /// Resolves `path` relative to the current `cwd` and updates `cwd`.
    pub fn set_cwd(&mut self, path: &str) -> Result<(), ShellError> {
        let norm = normalize_path(self.cwd(), path)?;
        let bytes = norm.as_str().as_bytes();
        self.cwd_len = bytes.len();
        for (dst, &src) in self.cwd.iter_mut().zip(bytes.iter()) {
            *dst = src;
        }
        Ok(())
    }

    /// Returns the number of active environment entries.
    pub fn count(&self) -> usize {
        let mut total = 0usize;
        for slot in &self.slots {
            if slot.occupied {
                total += 1;
            }
        }
        total
    }

    /// Looks up a variable value by exact `name`.
    pub fn get(&self, name: &str) -> Option<&str> {
        for slot in &self.slots {
            if slot.occupied && slot.name_str() == name {
                return Some(slot.value_str());
            }
        }
        None
    }

    /// Inserts or overwrites `name = value` in the fixed 16-slot variable table.
    pub fn set(&mut self, name: &str, value: &str) -> Result<(), ShellError> {
        let bad_name = name.is_empty() || name.len() > MAX_ENV_NAME;
        if bad_name || value.len() > MAX_ENV_VALUE {
            return Err(ShellError::CapacityExceeded);
        }
        for slot in &mut self.slots {
            if slot.occupied && slot.name_str() == name {
                slot.set_kv(name, value);
                return Ok(());
            }
        }
        for slot in &mut self.slots {
            if !slot.occupied {
                slot.set_kv(name, value);
                return Ok(());
            }
        }
        Err(ShellError::EnvFull)
    }

    /// Removes `name` if present, returning `true` if a variable was removed.
    pub fn unset(&mut self, name: &str) -> bool {
        for slot in &mut self.slots {
            if slot.occupied && slot.name_str() == name {
                slot.occupied = false;
                slot.name_len = 0;
                slot.value_len = 0;
                return true;
            }
        }
        false
    }
}
