//! The modules that are installed. To add or remove one, change only this list, the dependencies of this crate
//! and the directory of the module.

use nexus_module::Plugin;

/// Those of the client and of the worker. Each program loads its own. The user has no use for the examples,
/// so they come only if `NEXUS_EXAMPLES` is set.
pub fn all() -> Vec<Plugin> {
    let mut all = vec![
        nexus_module_memory::MEMORY,
        nexus_module_reminders::REMINDERS,
    ];
    if std::env::var_os("NEXUS_EXAMPLES").is_some() {
        all.extend(examples());
    }
    all
}

pub fn examples() -> [Plugin; 2] {
    [nexus_module_example::NOTES, nexus_module_example::TIMER]
}
