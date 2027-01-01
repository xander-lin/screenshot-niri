use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const POWERCAP: &str = "/sys/class/powercap";
// A conservative per-package ceiling, independent of configurable power limits.
const MAX_PACKAGE_POWER_W: u128 = 10_000;

pub(super) struct Energy {
    started: Instant,
    packages: Vec<Package>,
}

struct Package {
    path: PathBuf,
    before_uj: u64,
    range_uj: u64,
}

impl Energy {
    pub(super) fn start() -> io::Result<Self> {
        Self::start_in(Path::new(POWERCAP))
    }

    fn start_in(root: &Path) -> io::Result<Self> {
        // The MSR driver is named intel-rapl even on AMD. Use only one control
        // type; the other interfaces may expose the same physical packages.
        for driver in [
            "intel-rapl",
            "amd-rapl",
            "intel-rapl-tpmi",
            "intel-rapl-mmio",
        ] {
            let driver_path = root.join(driver);
            let zones = match fs::read_dir(&driver_path) {
                Ok(zones) => zones,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => return Err(at_path(&driver_path, error)),
            };
            let started = Instant::now();
            let mut packages = Vec::new();
            for zone in zones {
                let zone = zone.map_err(|error| at_path(&driver_path, error))?;
                let path = zone.path();
                // A top-level zone is driver:N; children are driver:N:M.
                let file_name = zone.file_name();
                let file_name = file_name.to_str().ok_or_else(|| {
                    io::Error::new(
                        ErrorKind::InvalidData,
                        format!("{}: zone filename is not UTF-8", path.display()),
                    )
                })?;
                let top_level = file_name.split_once(':').is_some_and(|(prefix, index)| {
                    prefix == driver && index.parse::<u32>().is_ok()
                });
                if !top_level {
                    continue;
                }
                let name_path = path.join("name");
                if !fs::read_to_string(&name_path)
                    .map_err(|error| at_path(&name_path, error))?
                    .trim()
                    .starts_with("package-")
                {
                    continue;
                }
                let range_uj = read_uj(&path, "max_energy_range_uj")?;
                let before_uj = read_uj(&path, "energy_uj")?;
                if range_uj == 0 {
                    return Err(io::Error::new(
                        ErrorKind::InvalidData,
                        format!("{}: energy counter range is zero", path.display()),
                    ));
                }
                if before_uj > range_uj {
                    return Err(io::Error::new(
                        ErrorKind::InvalidData,
                        format!(
                            "{}: initial reading exceeds the counter range",
                            path.display()
                        ),
                    ));
                }
                packages.push(Package {
                    path,
                    before_uj,
                    range_uj,
                });
            }
            if !packages.is_empty() {
                return Ok(Self { started, packages });
            }
        }
        Err(io::Error::new(
            ErrorKind::Unsupported,
            format!(
                "{}: no supported package energy counters found",
                root.display()
            ),
        ))
    }

    pub(super) fn finish(self) -> io::Result<f64> {
        let mut total_uj = 0_u64;
        for package in self.packages {
            let after_uj = read_uj(&package.path, "energy_uj")?;
            if read_uj(&package.path, "max_energy_range_uj")? != package.range_uj {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    format!("{}: energy counter range changed", package.path.display()),
                ));
            }
            let delta = delta_uj(
                package.before_uj,
                after_uj,
                package.range_uj,
                self.started.elapsed(),
            )
            .map_err(|error| at_path(&package.path, error))?;
            total_uj = total_uj.checked_add(delta).ok_or_else(|| {
                io::Error::new(ErrorKind::InvalidData, "total package energy overflowed")
            })?;
        }
        Ok(total_uj as f64 / 1_000_000.0)
    }
}

fn at_path(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{}: {error}", path.display()))
}

fn read_uj(path: &Path, field: &str) -> io::Result<u64> {
    let path = path.join(field);
    fs::read_to_string(&path)
        .map_err(|error| at_path(&path, error))?
        .trim()
        .parse()
        .map_err(|error| {
            io::Error::new(
                ErrorKind::InvalidData,
                format!("{}: invalid microjoule value: {error}", path.display()),
            )
        })
}

fn delta_uj(before: u64, after: u64, range: u64, elapsed: Duration) -> io::Result<u64> {
    if before > range || after > range {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "reading exceeds the energy counter range",
        ));
    }
    let ceiling_uj = elapsed.as_nanos() * MAX_PACKAGE_POWER_W / 1_000;
    // A full counter cycle could be hidden even when the reading increased.
    if ceiling_uj >= u128::from(range) {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "energy counter may have completed a full wrap",
        ));
    }
    let delta = after
        .checked_sub(before)
        .unwrap_or_else(|| range - before + after);
    if u128::from(delta) > ceiling_uj {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "energy delta exceeds the package power ceiling",
        ));
    }
    if delta == 0 {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "no measurable change in the package energy counter",
        ));
    }
    Ok(delta)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MOCK_RANGE_UJ: &str = "1000000000000000\n";

    fn zone(root: &Path, relative: &str, name: &str) -> PathBuf {
        let path = root.join(relative);
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("name"), name).unwrap();
        fs::write(path.join("energy_uj"), "5000000\n").unwrap();
        fs::write(path.join("max_energy_range_uj"), MOCK_RANGE_UJ).unwrap();
        path
    }

    #[test]
    fn sums_packages_from_one_driver_and_skips_subdomains_and_psys() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let first = zone(root, "intel-rapl/intel-rapl:0", "package-0\n");
        let second = zone(root, "intel-rapl/intel-rapl:1", "package-1\n");
        zone(root, "intel-rapl/intel-rapl:0/intel-rapl:0:0", "core\n");
        zone(root, "intel-rapl/intel-rapl:0:0", "package-0\n");
        zone(root, "intel-rapl/intel-rapl:2", "psys\n");
        zone(root, "intel-rapl-mmio/intel-rapl-mmio:0", "package-0\n");

        let mut energy = Energy::start_in(root).unwrap();
        energy.started -= Duration::from_secs(1);
        fs::write(first.join("energy_uj"), "6500000\n").unwrap();
        fs::write(second.join("energy_uj"), "7500000\n").unwrap();
        assert_eq!(energy.packages.len(), 2);
        assert_eq!(energy.finish().unwrap(), 4.0);
    }

    #[test]
    fn missing_or_changed_package_data_cannot_produce_a_partial_total() {
        let root = tempfile::tempdir().unwrap();
        assert!(matches!(
            Energy::start_in(root.path()),
            Err(error) if error.kind() == ErrorKind::Unsupported
        ));
        let package = zone(root.path(), "amd-rapl/amd-rapl:0", "package-0\n");
        let other = zone(root.path(), "amd-rapl/amd-rapl:1", "package-1\n");
        let mut energy = Energy::start_in(root.path()).unwrap();
        energy.started -= Duration::from_secs(1);
        fs::write(other.join("energy_uj"), "6000000\n").unwrap();
        fs::write(package.join("max_energy_range_uj"), "100\n").unwrap();
        let error = energy.finish().unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        assert!(error.to_string().contains("range changed"));

        fs::write(package.join("max_energy_range_uj"), MOCK_RANGE_UJ).unwrap();
        let mut energy = Energy::start_in(root.path()).unwrap();
        energy.started -= Duration::from_secs(1);
        fs::write(other.join("energy_uj"), "7000000\n").unwrap();
        fs::remove_file(package.join("energy_uj")).unwrap();
        assert_eq!(energy.finish().unwrap_err().kind(), ErrorKind::NotFound);
        assert!(matches!(
            Energy::start_in(root.path()),
            Err(error) if error.kind() == ErrorKind::NotFound
        ));
    }

    #[test]
    fn adding_counter_path_preserves_permission_denied() {
        let path = Path::new("package-0/energy_uj");
        let error = at_path(path, io::Error::from(ErrorKind::PermissionDenied));
        assert_eq!(error.kind(), ErrorKind::PermissionDenied);
        assert!(error.to_string().contains("package-0/energy_uj"));
    }

    #[test]
    fn rejects_malformed_and_invalid_initial_counter_values() {
        let root = tempfile::tempdir().unwrap();
        let package = zone(root.path(), "intel-rapl/intel-rapl:0", "package-0\n");
        let range = package.join("max_energy_range_uj");
        for (value, message) in [
            ("invalid\n", "invalid microjoule value"),
            ("0\n", "range is zero"),
            ("4999999\n", "initial reading exceeds"),
        ] {
            fs::write(&range, value).unwrap();
            assert!(matches!(
                Energy::start_in(root.path()),
                Err(error) if error.kind() == ErrorKind::InvalidData
                    && error.to_string().contains(message)
            ));
        }
    }

    #[test]
    fn unchanged_package_prevents_a_zero_or_partial_total() {
        let root = tempfile::tempdir().unwrap();
        let first = zone(root.path(), "intel-rapl/intel-rapl:0", "package-0\n");
        let energy = Energy::start_in(root.path()).unwrap();
        let error = energy.finish().unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        assert!(error.to_string().contains("no measurable change"));

        zone(root.path(), "intel-rapl/intel-rapl:1", "package-1\n");
        let mut energy = Energy::start_in(root.path()).unwrap();
        energy.started -= Duration::from_secs(1);
        fs::write(first.join("energy_uj"), "6000000\n").unwrap();
        let error = energy.finish().unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        assert!(error.to_string().contains("intel-rapl:1"));
        assert!(error.to_string().contains("no measurable change"));
    }

    #[test]
    fn wrap_must_be_plausible_and_unambiguous() {
        let short = Duration::from_millis(1);
        let range = 100_000_000;
        assert_eq!(
            delta_uj(98_000_000, 1_000_000, range, short).unwrap(),
            3_000_000
        );
        assert_eq!(delta_uj(98_000_000, 0, range, short).unwrap(), 2_000_000);
        for (result, message) in [
            (
                delta_uj(20_000_000, 1_000_000, range, short),
                "power ceiling",
            ),
            (delta_uj(1, 2, range, Duration::from_secs(1)), "full wrap"),
            (
                delta_uj(1, range + 1, range, short),
                "exceeds the energy counter range",
            ),
        ] {
            let error = result.unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert!(error.to_string().contains(message));
        }
    }
}
