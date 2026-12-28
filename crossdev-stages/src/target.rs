use camino::{Utf8Path, Utf8PathBuf};

use crate::container::{destroy_dir, unpack_tarball};
use crate::error::{Error, Result};
use crate::portage::{MakeConf, Portage};
use crate::sandbox::Sandbox;
use crate::stage::{chost_for_arch, default_cflags, gentoo_profile};
use crate::workspace::Workspace;

/// A cross-compiled Gentoo stage for the target arch.
pub struct Target {
    pub dir: Utf8PathBuf,
    pub arch: String,
}

/// Lifecycle of a target stage, derived from its `.stage1` / `.updated` markers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetState {
    Unpacked,
    Stage1 { updated: Option<String> },
}

impl TargetState {
    pub fn label(&self) -> &'static str {
        match self {
            TargetState::Unpacked => "unpacked",
            TargetState::Stage1 { .. } => "stage1",
        }
    }

    pub fn updated(&self) -> Option<&str> {
        match self {
            TargetState::Stage1 { updated } => updated.as_deref(),
            TargetState::Unpacked => None,
        }
    }
}

/// Read target state directly from a directory (no `.arch` needed).
pub fn state_of(dir: &Utf8Path) -> TargetState {
    if !dir.join(".stage1").exists() {
        return TargetState::Unpacked;
    }
    let updated = std::fs::read_to_string(dir.join(".updated"))
        .ok()
        .map(|s| s.trim().to_string());
    TargetState::Stage1 { updated }
}

impl Target {
    pub fn open(dir: Utf8PathBuf) -> Result<Self> {
        let arch = std::fs::read_to_string(dir.join(".arch"))
            .map(|s| s.trim().to_string())
            .map_err(|_| Error::TargetNotFound(dir.to_string()))?;
        Ok(Self { dir, arch })
    }

    /// Create a new target stage by unpacking a stage3 source tarball (catalyst: `source_path`).
    /// Writes a `.arch` marker on success.
    pub fn create(ws: &Workspace, name: &str, arch: &str, source_stage: &Utf8Path) -> Result<Self> {
        let dir = ws.target(name);
        if dir.is_dir() {
            tracing::info!("Target {} already exists, skipping unpack.", name);
            return Self::open(dir);
        }
        tracing::info!("Unpacking stage3 into target {}…", dir);
        unpack_tarball(source_stage, &dir, ws.base())?;
        std::fs::write(dir.join(".arch"), arch)?;
        tracing::info!("Target {} created.", name);
        Ok(Self {
            dir,
            arch: arch.to_string(),
        })
    }

    /// Current lifecycle state, from the `.stage1` / `.updated` markers.
    pub fn state(&self) -> TargetState {
        state_of(&self.dir)
    }

    /// Refuse to update a stage that was never bootstrapped. Without this
    /// guard, `@world` could run on a bare unpacked stage3 and still write
    /// `.updated`, producing a state that never legitimately existed.
    fn ensure_stage1(&self) -> Result<()> {
        if self.state() == TargetState::Unpacked {
            return Err(Error::CommandFailed {
                code: 1,
                reason: "target not bootstrapped; run 'target stage1' first".into(),
            });
        }
        Ok(())
    }

    /// Bootstrap the target: cross-emerge baselayout → packages.build → portage.
    /// Idempotent via `.stage1` marker.
    pub fn build_stage1(&self, sandbox: &Sandbox) -> Result<()> {
        if self.dir.join(".stage1").exists() {
            tracing::info!("Stage1 already built, skipping.");
            return Ok(());
        }
        let chost = chost_for_arch(&self.arch)?;

        // Write target portage config and copy profile before first emerge.
        tracing::info!("Preparing target portage configuration…");
        self.prepare_portage(sandbox, &chost)?;

        let runner = sandbox.runner().with_target(&self.dir);
        tracing::info!("Logs at: {}", runner.log_dir());
        let portage = Portage::new(&runner, sandbox.backend());

        tracing::info!("Cross-emerging baselayout…");
        portage.cross_emerge_build(&chost, &["sys-apps/baselayout"])?;

        tracing::info!("Cross-emerging packages.build…");
        portage.cross_emerge(&chost, &[&portage.packages_build()?])?;

        tracing::info!("Cross-emerging portage…");
        portage.cross_emerge_build(&chost, &["sys-apps/portage"])?;

        self.update_ldconfig(sandbox)?;

        std::fs::write(self.dir.join(".stage1"), chrono::Utc::now().to_rfc3339())?;
        tracing::info!("Stage1 complete.");
        Ok(())
    }

    /// Update the target stage (`@world` rebuild).
    pub fn update(&self, sandbox: &Sandbox) -> Result<()> {
        self.ensure_stage1()?;
        let chost = chost_for_arch(&self.arch)?;
        let runner = sandbox.runner().with_target(&self.dir);
        let portage = Portage::new(&runner, sandbox.backend());

        // Update the cross-toolchain in the crossdev prefix first (no ROOT=/target).
        tracing::info!("Updating crossdev prefix: gcc, binutils-libs, @system…");
        portage.cross_emerge_crossdev(&chost, &["sys-devel/gcc"])?;
        portage.cross_emerge_crossdev(&chost, &["sys-libs/binutils-libs"])?;
        portage.cross_emerge_crossdev(&chost, &["-u", "system"])?;

        // Rebuild @world in the target.
        tracing::info!("Rebuilding @world in target…");
        portage.cross_emerge_world(&chost)?;

        self.update_ldconfig(sandbox)?;
        std::fs::write(self.dir.join(".updated"), chrono::Utc::now().to_rfc3339())?;
        Ok(())
    }

    /// Cross-emerge specific packages into the target.
    pub fn install(&self, sandbox: &Sandbox, packages: &[&str]) -> Result<()> {
        let chost = chost_for_arch(&self.arch)?;
        let runner = sandbox.runner().with_target(&self.dir);
        let portage = Portage::new(&runner, sandbox.backend());
        portage.cross_emerge(&chost, packages)
    }

    /// Run `ldconfig` inside the target stage.
    pub fn update_ldconfig(&self, sandbox: &Sandbox) -> Result<()> {
        tracing::info!("Updating ldconfig in target…");
        let runner = sandbox.runner().with_target(&self.dir);
        runner.run("ldconfig -v -r /target")
    }

    /// Write the target's make.conf, copy the profile overrides of the crossdev
    /// prefix in the sandbox and link the arch's profile.
    fn prepare_portage(&self, sandbox: &Sandbox, chost: &str) -> Result<()> {
        let portage_dir = self.dir.join("etc/portage");
        std::fs::create_dir_all(&portage_dir)?;

        MakeConf {
            arch: &self.arch,
            chost: Some(chost),
            cflags: Some(default_cflags(&self.arch)),
            mirror: None,
            binhost: None,
        }
        .write(&portage_dir)?;

        // The crossdev prefix's local profile overrides apply to the target too.
        let src_portage = sandbox.dir.join(format!("usr/{chost}/etc/portage"));

        copy_profile_overrides(&src_portage.join("profile"), &portage_dir.join("profile"))?;

        self.link_profile()
    }

    /// Point `make.profile` at the arch's profile in the target's own Gentoo tree.
    ///
    /// The crossdev prefix's link may name a profile that exists only in the sandbox.
    fn link_profile(&self) -> Result<()> {
        let profile = gentoo_profile(&self.arch)?;
        let link = self.dir.join("etc/portage/make.profile");
        if link.is_symlink() || link.exists() {
            std::fs::remove_file(&link)?;
        }
        std::os::unix::fs::symlink(
            format!("../../var/db/repos/gentoo/profiles/{profile}"),
            &link,
        )?;
        Ok(())
    }
}

/// Remove a target directory (via hakoniwa to handle root-owned files).
pub fn destroy(ws: &Workspace, name: &str) -> Result<()> {
    let dir = ws.target(name);
    if !dir.is_dir() {
        return Err(Error::TargetNotFound(name.into()));
    }
    println!("Removing target: {name}");
    destroy_dir(&dir, ws.base())?;
    println!("Target '{name}' removed.");
    Ok(())
}

/// List all target directories with their state.
pub fn list(ws: &Workspace) -> Result<Vec<TargetInfo>> {
    let dirs = ws.list_targets()?;
    Ok(dirs
        .into_iter()
        .map(|dir| {
            let arch = crate::workspace::read_arch(&dir).unwrap_or_else(|| "unknown".into());
            let state = state_of(&dir);
            let name = dir.file_name().unwrap_or("").to_string();
            TargetInfo { name, arch, state }
        })
        .collect())
}

pub struct TargetInfo {
    pub name: String,
    pub arch: String,
    pub state: TargetState,
}

/// Copy what `src` holds, if it exists, into `dst`, which a stage3 may have brought already.
fn copy_profile_overrides(src: &Utf8Path, dst: &Utf8Path) -> Result<()> {
    if !src.is_dir() {
        return Ok(());
    }
    std::fs::create_dir_all(dst)?;
    // Without the `/.`, cp would put `src` itself into an existing `dst`.
    let status = std::process::Command::new("cp")
        .args(["-a", &format!("{src}/."), dst.as_str()])
        .status()?;
    if !status.success() {
        return Err(Error::CommandFailed {
            code: status.code().unwrap_or(-1),
            reason: format!("cp -a {src} failed"),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(Utf8PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = Utf8PathBuf::try_from(std::env::temp_dir().join(format!(
                "crossdev-stages-target-{tag}-{}",
                std::process::id()
            )))
            .unwrap();
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn target(&self) -> Target {
            Target {
                dir: self.0.clone(),
                arch: "x86_64".into(),
            }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn state_from_markers() {
        let dir = TempDir::new("state");
        assert_eq!(state_of(dir.target().dir.as_path()), TargetState::Unpacked);
        std::fs::write(dir.0.join(".stage1"), "").unwrap();
        assert_eq!(
            state_of(dir.target().dir.as_path()),
            TargetState::Stage1 { updated: None }
        );
        std::fs::write(dir.0.join(".updated"), "2026-01-01T00:00:00Z\n").unwrap();
        assert_eq!(
            state_of(dir.target().dir.as_path()),
            TargetState::Stage1 {
                updated: Some("2026-01-01T00:00:00Z".into())
            }
        );
    }

    #[test]
    fn update_requires_stage1() {
        let dir = TempDir::new("guard");
        let tgt = dir.target();
        assert!(tgt.ensure_stage1().is_err());
        std::fs::write(dir.0.join(".stage1"), "").unwrap();
        assert!(tgt.ensure_stage1().is_ok());
    }

    #[test]
    fn state_labels_and_timestamp() {
        let state = TargetState::Stage1 {
            updated: Some("ts".into()),
        };
        assert_eq!(state.label(), "stage1");
        assert_eq!(state.updated(), Some("ts"));
        assert_eq!(TargetState::Unpacked.label(), "unpacked");
        assert_eq!(TargetState::Unpacked.updated(), None);
    }

    #[test]
    fn profile_overrides_land_in_the_profile_a_stage3_has() {
        let tmp = TempDir::new("overrides");
        let (src, dst) = (tmp.0.join("src"), tmp.0.join("etc/profile"));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("use.force"), "kernel_linux").unwrap();
        std::fs::write(dst.join("package.use"), "").unwrap();

        copy_profile_overrides(&src, &dst).unwrap();

        assert!(dst.join("use.force").is_file());
        assert!(dst.join("package.use").is_file());
        assert!(!dst.join("src").exists());
    }

    #[test]
    fn profile_link_resolves_inside_the_target() {
        let tmp = TempDir::new("profile");
        let target = tmp.target();
        let profile = format!(
            "var/db/repos/gentoo/profiles/{}",
            gentoo_profile(&target.arch).unwrap()
        );
        std::fs::create_dir_all(tmp.0.join(&profile)).unwrap();
        std::fs::create_dir_all(tmp.0.join("etc/portage")).unwrap();
        let link = tmp.0.join("etc/portage/make.profile");
        std::os::unix::fs::symlink("/usr/sandbox-only/profile", &link).unwrap();

        target.link_profile().unwrap();

        assert_eq!(
            link.canonicalize_utf8().unwrap(),
            tmp.0.join(&profile).canonicalize_utf8().unwrap()
        );
    }
}
