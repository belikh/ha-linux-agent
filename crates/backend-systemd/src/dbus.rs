use zbus::proxy;
use zbus::zvariant::OwnedObjectPath;

/// One row returned by `org.freedesktop.systemd1.Manager.ListUnits` /
/// `ListUnitsByStates`:
/// `(name, description, load_state, active_state, sub_state, following, unit_path, job_id, job_type, job_path)`.
pub type UnitInfo = (
    String,
    String,
    String,
    String,
    String,
    String,
    OwnedObjectPath,
    u32,
    String,
    OwnedObjectPath,
);

/// D-Bus proxy for `org.freedesktop.systemd1.Manager` on the system bus.
#[proxy(
    interface = "org.freedesktop.systemd1.Manager",
    default_service = "org.freedesktop.systemd1",
    default_path = "/org/freedesktop/systemd1"
)]
pub trait SystemdManager {
    /// Overall systemd manager state: `"initializing"`, `"starting"`,
    /// `"running"`, `"degraded"`, `"maintenance"`, `"stopping"`, etc.
    #[zbus(property)]
    fn system_state(&self) -> zbus::Result<String>;

    /// Lists units filtered by active state (e.g. `&["failed"]`).
    #[zbus(name = "ListUnitsByStates")]
    fn list_units_by_states(&self, states: &[&str]) -> zbus::Result<Vec<UnitInfo>>;

    /// Lists all currently loaded units.
    #[zbus(name = "ListUnits")]
    fn list_units(&self) -> zbus::Result<Vec<UnitInfo>>;

    /// Returns the object path of a currently loaded unit.
    #[zbus(name = "GetUnit")]
    fn get_unit(&self, name: &str) -> zbus::Result<OwnedObjectPath>;

    /// Loads a unit if not already loaded and returns its object path.
    #[zbus(name = "LoadUnit")]
    fn load_unit(&self, name: &str) -> zbus::Result<OwnedObjectPath>;

    /// Instructs systemd to start emitting D-Bus signals (`JobRemoved`,
    /// `PropertiesChanged`, etc.) for this client.
    #[zbus(name = "Subscribe")]
    fn subscribe(&self) -> zbus::Result<()>;

    /// Emitted whenever a systemd job finishes (`result` is `"done"`,
    /// `"canceled"`, `"timeout"`, `"failed"`, `"dependency"`, or `"skipped"`).
    #[zbus(signal, name = "JobRemoved")]
    fn job_removed(
        &self,
        id: u32,
        job: OwnedObjectPath,
        unit: String,
        result: String,
    ) -> zbus::Result<()>;
}

/// D-Bus proxy for an individual `org.freedesktop.systemd1.Unit`.
#[proxy(
    interface = "org.freedesktop.systemd1.Unit",
    default_service = "org.freedesktop.systemd1"
)]
pub trait SystemdUnit {
    /// Active state of the unit: `"active"`, `"reloading"`, `"inactive"`,
    /// `"failed"`, `"activating"`, `"deactivating"`, `"maintenance"`.
    #[zbus(property)]
    fn active_state(&self) -> zbus::Result<String>;
}
