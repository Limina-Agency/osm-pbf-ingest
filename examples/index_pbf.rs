//! Index a PBF for the passes that come after: its blob index, what each blob
//! holds with its id ranges, and the node histogram of a balanced split.
//!
//! Usage:
//!   cargo run --release --example index_pbf -- <in.osm.pbf> [--index <out.idx>]
//!       [--stride <n> | --no-histogram] [--no-node-cells] [--threads <n>]
//!   curl -sSf <url> | index_pbf --stdin <out.osm.pbf> [--index <out.idx>] ...
//!
//! With `--stdin`, the PBF is read from standard input and written to the
//! given path on the way, so a download is indexed as it arrives and never
//! read back for it. The index goes to `<pbf>.idx` unless `--index` says
//! otherwise; `split_shards --index` takes it. The stride is the one the
//! balanced split will use (`split_shards --stride`, 8 by default).
//!
//! The index also holds the map cell of every node, which spares that split
//! a read of all the node blobs. That is most of its size (Germany: 96 MB
//! beside a 6 GB PBF); `--no-node-cells` leaves them out.

//! With one writer per pair, the PBF is authoritative. An interrupted
//! publication can leave its index absent. Run `index_pbf <pbf> --index <idx>`
//! with the original histogram options before the next indexed split.
//! Recovery reads the PBF once. Readers needing a stable pair must coordinate
//! with the writer. Use distinct output paths in trusted directories on local storage.

use osm_pbf_ingest::index_file::PreparedIndex;
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;
use tempfile::NamedTempFile;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn stage(path: &Path) -> Result<NamedTempFile, String> {
    let builder = tempfile::Builder::new();
    #[cfg(unix)]
    let builder = {
        use std::os::unix::fs::PermissionsExt;
        let mut builder = builder;
        builder.permissions(std::fs::Permissions::from_mode(0o666));
        builder
    };
    let file = builder
        .tempfile_in(parent(path))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    match path.symlink_metadata() {
        Ok(metadata) if metadata.is_file() => {
            // Preserve the write-access requirement and mode of an existing output.
            std::fs::OpenOptions::new()
                .write(true)
                .open(path)
                .and_then(|_| file.as_file().set_permissions(metadata.permissions()))
                .map_err(|e| format!("{}: {e}", path.display()))?;
        }
        Ok(_) => return Err(format!("{}: expected a regular file", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("{}: {e}", path.display())),
    }
    Ok(file)
}

fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn distinct_outputs(pbf: &Path, index: &Path) -> Result<(), String> {
    let entry = |path: &Path| -> Result<PathBuf, String> {
        let name = path
            .file_name()
            .ok_or_else(|| format!("invalid output {}", path.display()))?;
        let directory = parent(path).canonicalize().map_err(|e| e.to_string())?;
        #[cfg(windows)]
        {
            // Resolve the actual spelling (and short-name aliases) of an
            // existing entry. A missing output is allowed on the first run.
            match path.canonicalize() {
                Ok(existing) => return Ok(existing),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("{}: {e}", path.display())),
            }
        }
        Ok(directory.join(name))
    };
    let pbf = entry(pbf)?;
    let index = entry(index)?;
    let same = pbf == index;
    #[cfg(windows)]
    let same = same
        || (pbf.parent() == index.parent() && windows_name_key(&pbf) == windows_name_key(&index));
    if same {
        return Err("PBF and index need distinct paths".into());
    }
    Ok(())
}

#[cfg(windows)]
fn windows_name_key(path: &Path) -> String {
    // Conservatively reject names that differ only by case or trailing dots
    // and spaces, even if neither output exists yet.
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .trim_end_matches(['.', ' '])
        .to_uppercase()
}

#[cfg(unix)]
fn sync_parent(path: &Path) -> Result<(), String> {
    std::fs::File::open(parent(path))
        .and_then(|dir| dir.sync_all())
        .map_err(|e| format!("sync directory of {}: {e}", path.display()))
}

// std has no portable directory fsync. File contents are still synced.
#[cfg(not(unix))]
fn sync_parent(_: &Path) -> Result<(), String> {
    Ok(())
}

fn publish_index(staged: NamedTempFile, index: &Path) -> Result<(), String> {
    staged
        .persist(index)
        .map_err(|e| format!("{}: {e}", index.display()))?;
    sync_parent(index)
}

/// What the index holds beside the blobs.
#[derive(Clone, Copy)]
struct Contents {
    stride: Option<usize>,
    node_cells: bool,
}

impl Contents {
    /// Indexes the PBF `reader` reads into the file at `index`.
    fn build(
        self,
        reader: impl Read,
        tee: Option<&mut dyn Write>,
        index: &Path,
    ) -> Result<PreparedIndex, String> {
        if self.node_cells {
            return PreparedIndex::build_to(reader, tee, self.stride, index);
        }
        let prepared = PreparedIndex::build(reader, tee, self.stride)?;
        prepared.write(index)?;
        Ok(prepared)
    }
}

fn index_stream(
    reader: impl Read,
    pbf: &Path,
    index: &Path,
    contents: Contents,
    publish: impl FnOnce(NamedTempFile, &Path) -> Result<(), String>,
) -> Result<PreparedIndex, String> {
    distinct_outputs(pbf, index)?;
    let staged_pbf = stage(pbf)?;
    let staged_index = stage(index)?;
    let mut out = BufWriter::with_capacity(8 << 20, staged_pbf.as_file());
    let prepared = contents.build(
        reader,
        Some(&mut out as &mut dyn Write),
        staged_index.path(),
    )?;
    out.into_inner()
        .map_err(|e| e.to_string())?
        .sync_all()
        .map_err(|e| e.to_string())?;
    staged_index
        .as_file()
        .sync_all()
        .map_err(|e| e.to_string())?;
    replace_source(staged_pbf, pbf, index)?;
    publish(staged_index, index)?;
    Ok(prepared)
}

fn replace_source(staged_pbf: NamedTempFile, pbf: &Path, index: &Path) -> Result<(), String> {
    // Invalidate the derived file before switching its source.
    match std::fs::remove_file(index) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("{}: {e}", index.display())),
    }
    sync_parent(index)?;
    staged_pbf
        .persist(pbf)
        .map_err(|e| format!("{}: {e}", pbf.display()))?;
    sync_parent(pbf)
}

fn rebuild(pbf: &Path, index: &Path, contents: Contents) -> Result<PreparedIndex, String> {
    distinct_outputs(pbf, index)?;
    let staged = stage(index)?;
    let file = std::fs::File::open(pbf).map_err(|e| format!("{}: {e}", pbf.display()))?;
    let prepared = contents.build(file, None, staged.path())?;
    staged.as_file().sync_all().map_err(|e| e.to_string())?;
    publish_index(staged, index)?;
    Ok(prepared)
}

fn main() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let mut pbf = None;
    let mut stdin = false;
    let mut index = None;
    let mut stride = Some(8usize);
    let mut node_cells = true;
    let mut threads = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--stdin" => {
                stdin = true;
                pbf = Some(PathBuf::from(args.next().ok_or("--stdin <out.osm.pbf>")?));
            }
            "--index" => index = Some(PathBuf::from(args.next().ok_or("--index path")?)),
            "--stride" => {
                stride = Some(
                    args.next()
                        .ok_or("--stride n")?
                        .parse()
                        .map_err(|_| "--stride n")?,
                )
            }
            "--no-histogram" => stride = None,
            "--no-node-cells" => node_cells = false,
            "--threads" => {
                threads = Some(
                    args.next()
                        .ok_or("--threads n")?
                        .parse::<usize>()
                        .map_err(|_| "--threads n")?,
                )
            }
            other if !other.starts_with("--") && pbf.is_none() => pbf = Some(PathBuf::from(other)),
            other => return Err(format!("unknown argument {other}")),
        }
    }
    let pbf = pbf.ok_or("give a PBF, or --stdin <out.osm.pbf>")?;
    if let Some(threads) = threads {
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build_global()
            .map_err(|e| e.to_string())?;
    }
    let start = Instant::now();
    let index = index.unwrap_or_else(|| PreparedIndex::default_path(&pbf));
    let contents = Contents { stride, node_cells };
    let prepared = if stdin {
        index_stream(
            std::io::stdin().lock(),
            &pbf,
            &index,
            contents,
            publish_index,
        )?
    } else {
        rebuild(&pbf, &index, contents)?
    };
    let bytes = std::fs::metadata(&index).map(|m| m.len()).unwrap_or(0);
    eprintln!(
        "indexed {} blobs of {} in {:.1}s: {} ({bytes} bytes, {:?})",
        prepared.index().data_blobs().len(),
        pbf.display(),
        start.elapsed().as_secs_f64(),
        index.display(),
        prepared.summary().method,
    );
    Ok(())
}

#[cfg(test)]
#[allow(dead_code)]
#[path = "../src/test_pbf.rs"]
mod test_pbf;

#[cfg(test)]
mod tests {
    use super::*;

    const CONTENTS: Contents = Contents {
        stride: None,
        node_cells: true,
    };

    #[test]
    fn rebuild_after_interruption_between_publications() {
        let dir = tempfile::tempdir().unwrap();
        let pbf = dir.path().join("input.pbf");
        let index = PreparedIndex::default_path(&pbf);
        let old = test_pbf::pbf_file(true, &[]);
        index_stream(old.as_slice(), &pbf, &index, CONTENTS, publish_index).unwrap();
        PreparedIndex::read(&index, &pbf).unwrap();

        let new = test_pbf::sorted_fixture();
        // Simulate a failed final rename in the same path the CLI uses.
        let result = index_stream(new.as_slice(), &pbf, &index, CONTENTS, |_, _| {
            Err("interrupted before index publication".into())
        });
        assert_eq!(
            result.err().as_deref(),
            Some("interrupted before index publication")
        );
        assert!(!index.try_exists().unwrap());
        assert_eq!(std::fs::read(&pbf).unwrap(), new);
        rebuild(&pbf, &index, CONTENTS).unwrap();
        let recovered = PreparedIndex::read(&index, &pbf).unwrap();
        assert!(!recovered.index().data_blobs().is_empty());
    }

    #[test]
    fn truncated_stream_preserves_both_existing_outputs() {
        let dir = tempfile::tempdir().unwrap();
        let pbf = dir.path().join("input.pbf");
        let index = PreparedIndex::default_path(&pbf);
        let original = test_pbf::sorted_fixture();
        index_stream(original.as_slice(), &pbf, &index, CONTENTS, publish_index).unwrap();
        let original_index = std::fs::read(&index).unwrap();
        assert!(index_stream(&[0, 0][..], &pbf, &index, CONTENTS, publish_index).is_err());
        assert_eq!(std::fs::read(&pbf).unwrap(), original);
        assert_eq!(std::fs::read(&index).unwrap(), original_index);
        PreparedIndex::read(&index, &pbf).unwrap();
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }
    #[cfg(windows)]
    #[test]
    fn case_alias_cannot_overwrite_the_pbf_with_its_index() {
        let dir = tempfile::tempdir().unwrap();
        let pbf = dir.path().join("input.osm.pbf");
        let index = dir.path().join("INPUT.OSM.PBF");
        assert!(distinct_outputs(&pbf, &index).is_err());
        let original = test_pbf::pbf_file(true, &[]);
        std::fs::write(&pbf, &original).unwrap();
        if !index.try_exists().unwrap() {
            return; // Windows also supports case-sensitive directories.
        }

        let new = test_pbf::sorted_fixture();
        let streamed = index_stream(new.as_slice(), &pbf, &index, CONTENTS, publish_index);
        assert_eq!(
            streamed.err().as_deref(),
            Some("PBF and index need distinct paths")
        );
        let rebuilt = rebuild(&pbf, &index, CONTENTS);
        assert_eq!(
            rebuilt.err().as_deref(),
            Some("PBF and index need distinct paths")
        );
        assert_eq!(std::fs::read(&pbf).unwrap(), original);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
