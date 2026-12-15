pub(crate) enum CoreStartup<External, Owned> {
    External(External),
    Owned(Owned),
}

pub(crate) fn attach_or_prepare<External, Owned, Error>(
    mut existing: impl FnMut() -> Option<External>,
    mut prepare: impl FnMut() -> Result<Owned, Error>,
) -> Result<CoreStartup<External, Owned>, Error> {
    if let Some(connection) = existing() {
        return Ok(CoreStartup::External(connection));
    }
    match prepare() {
        Ok(owned) => Ok(CoreStartup::Owned(owned)),
        // Core may become visible or retain ownership between the first probe
        // and preparation; one fresh authenticated probe can then attach safely.
        Err(original_error) => existing().map(CoreStartup::External).ok_or(original_error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn attaches_when_core_appears_between_probe_and_prepare() {
        let probes = Cell::new(0);
        let result = attach_or_prepare(
            || {
                let attempt = probes.get();
                probes.set(attempt + 1);
                (attempt == 1).then_some("authenticated connection")
            },
            || Err::<(), _>("petcrew_core_already_running"),
        );

        assert!(matches!(
            result,
            Ok(CoreStartup::External("authenticated connection"))
        ));
        assert_eq!(probes.get(), 2);
    }

    #[test]
    fn healthy_core_skips_prepare_and_owned_startup_runs_once() {
        let prepares = Cell::new(0);
        let attached = attach_or_prepare(
            || Some("connection"),
            || {
                prepares.set(prepares.get() + 1);
                Ok::<_, &'static str>("owned")
            },
        )
        .unwrap();
        assert!(matches!(attached, CoreStartup::External("connection")));
        assert_eq!(prepares.get(), 0);

        let prepares = Cell::new(0);
        let owned = attach_or_prepare(
            || None::<&str>,
            || {
                prepares.set(prepares.get() + 1);
                Ok::<_, &'static str>("owned")
            },
        )
        .unwrap();
        assert!(matches!(owned, CoreStartup::Owned("owned")));
        assert_eq!(prepares.get(), 1);
    }

    #[test]
    fn original_prepare_error_survives_failed_recheck() {
        let probes = Cell::new(0);
        let result = attach_or_prepare(
            || {
                probes.set(probes.get() + 1);
                None::<&str>
            },
            || Err::<(), _>("original prepare error"),
        );
        assert!(matches!(result, Err("original prepare error")));
        assert_eq!(probes.get(), 2);
    }

    #[test]
    fn successful_prepare_does_not_do_recovery_probe() {
        let probes = Cell::new(0);
        let owned = attach_or_prepare(
            || {
                probes.set(probes.get() + 1);
                None::<&str>
            },
            || Ok::<_, &'static str>("owned"),
        )
        .unwrap();
        assert!(matches!(owned, CoreStartup::Owned("owned")));
        assert_eq!(probes.get(), 1);
    }
}
