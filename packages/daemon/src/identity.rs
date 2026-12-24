//! Whose ghost this is and where: a machine has
//! one ghost for the one person it belongs to, so it is "the ghost of dous on
//! alarm" and has no name of its own.
use crate::env::Env;
use std::path::Path;

/// The owner's login and the machine's name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub owner: String,
    pub machine: String,
}

fn os_hostname() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: `gethostname` writes a NUL-terminated string into `buf` up to `buf.len()`.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc != 0 {
        return None;
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let name = String::from_utf8_lossy(&buf[..end]).trim().to_string();
    (!name.is_empty()).then_some(name)
}

impl Identity {
    /// From the environment the daemon runs in: the login is `USER`, else `LOGNAME`, else the home directory's
    /// name; the machine is `HOSTNAME`, else the kernel's own word for it, without a domain.
    pub fn of(env: &Env, home: &Path) -> Self {
        let said = |name: &str| env.get(name).map(|value| value.trim().to_string()).filter(|value| !value.is_empty());
        let owner = said("USER")
            .or_else(|| said("LOGNAME"))
            .or_else(|| home.file_name().map(|name| name.to_string_lossy().into_owned()))
            .unwrap_or_else(|| "owner".to_string());
        let machine = said("HOSTNAME")
            .or_else(|| std::fs::read_to_string("/proc/sys/kernel/hostname").ok().map(|name| name.trim().to_string()).filter(|name| !name.is_empty()))
            .or_else(os_hostname)
            .unwrap_or_else(|| "this machine".to_string());
        let machine = machine.split('.').next().unwrap_or(&machine).to_string();
        Self { owner, machine }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ghost_is_its_owners_on_its_machine() {
        let env = |pairs: &[(&str, &str)]| pairs.iter().map(|(name, value)| (name.to_string(), value.to_string())).collect::<Env>();
        let home = Path::new("/home/dous");
        let named = Identity::of(&env(&[("USER", "dous"), ("HOSTNAME", "alarm.tail1.ts.net")]), home);
        assert_eq!(named, Identity { owner: "dous".into(), machine: "alarm".into() });
        // Nothing said of the login: the home directory's name.
        assert_eq!(
            Identity::of(&env(&[("LOGNAME", " "), ("HOSTNAME", "beelink")]), home),
            Identity { owner: "dous".into(), machine: "beelink".into() }
        );
        assert_eq!(Identity::of(&env(&[("LOGNAME", "x"), ("HOSTNAME", "beelink")]), home).owner, "x");
        // Nothing said of the machine: the kernel's word, which every machine has.
        assert!(!Identity::of(&env(&[]), home).machine.is_empty());
    }
}
