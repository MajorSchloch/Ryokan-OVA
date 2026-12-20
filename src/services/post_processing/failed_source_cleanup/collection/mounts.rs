//! Two bind mounts can have different visible ancestors even when one
//! exposes part of the other. Compare their backing filesystem paths.
use std::path::{Path, PathBuf};

struct Mount<'a> {
    id: u64,
    device: &'a str,
    backing: PathBuf,
    point: PathBuf,
}

fn parse(line: &str) -> Option<Mount<'_>> {
    // Decode the kernel's escapes for spaces, tabs, LF and backslashes.
    let path = |field: &str| {
        let p = PathBuf::from(
            field
                .replace("\\040", " ")
                .replace("\\011", "\t")
                .replace("\\012", "\n")
                .replace("\\134", "\\"),
        );
        p.is_absolute().then_some(p)
    };
    let mut fields = line.split_ascii_whitespace();
    let id = fields.next()?.parse().ok()?;
    fields.next()?;
    Some(Mount {
        id,
        device: fields.next()?,
        backing: path(fields.next()?)?,
        point: path(fields.next()?)?,
    })
}

fn separate(mounts: &[Mount<'_>], download: (&Path, u64), protected: (&Path, u64)) -> bool {
    let backing = |(path, id): (&Path, u64)| {
        let m = mounts.iter().find(|m| m.id == id)?;
        Some((m.device, m.backing.join(path.strip_prefix(&m.point).ok()?)))
    };
    let (Some((dev, target)), Some((other, area))) = (backing(download), backing(protected)) else {
        return false;
    };
    let overlaps = |p: &Path| target.starts_with(p) || p.starts_with(&target);
    if dev == other && overlaps(&area) {
        return false;
    }
    // A subfolder of a protected directory may expose this source too.
    !mounts
        .iter()
        .any(|m| m.point.starts_with(protected.0) && m.device == dev && overlaps(&m.backing))
}

#[cfg(target_os = "linux")]
pub(super) fn check(root: &Path, protected: &[PathBuf]) -> Result<(), String> {
    let info = std::fs::read_to_string("/proc/self/mountinfo").map_err(super::error)?;
    let mounts: Vec<_> = info
        .lines()
        .map(parse)
        .collect::<Option<_>>()
        .ok_or("Unknown mount layout")?;
    let id = super::walk::mount(root)?;
    for area in protected {
        let actual = match area.canonicalize() {
            Ok(p) => p,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return Err("Cannot verify a protected mount".into()),
        };
        if !separate(&mounts, (root, id), (&actual, super::walk::mount(&actual)?)) {
            return Err("Download mount may overlap a protected location".into());
        }
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn rejects_hidden_library_subtrees_and_reverse_bind_mounts() {
    let table = [
        "1 0 0:1 / / rw - overlay overlay rw",
        r"2 1 8:1 /media/My\040Library /anime rw - ext4 disk rw",
        r"3 1 8:1 /media/My\040Library/Series /downloads rw - ext4 disk rw",
        "4 1 8:1 /other /safe rw - ext4 disk rw",
        "5 2 8:1 /other/job /anime/overlay rw - ext4 disk rw",
    ]
    .map(|s| parse(s).unwrap());
    let library = (Path::new("/anime"), 2);
    assert!(!separate(&table, (Path::new("/downloads"), 3), library));
    assert!(!separate(&table, (Path::new("/safe"), 4), library));
    assert!(!separate(&table, (Path::new("/safe"), 7), library));
    assert!(separate(&table, (Path::new("/safe/jobs"), 4), library));
}
