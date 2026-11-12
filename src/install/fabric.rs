use crate::{
    Error,
    download::{
        Tempable,
        meta::{VersionMeta, fabric},
    },
    install::Installer,
    paths::MinecraftPaths,
    progress::Progress,
    version::Version,
};

#[allow(clippy::double_must_use)]
#[async_trait::async_trait]
pub trait InstallFabricExt {
    async fn install_fabric(
        mut version: Version,
        vanilla_version: &str,
        loader_version: &str,
        paths: &MinecraftPaths,
        progress: Option<&dyn Progress>,
    ) -> Result<Version, Error> {
        if let Some(p) = progress {
            p.spinner("Fetching Fabric manifest...");
        }
        let manifest = fabric::Manifest::load_or(&paths.fabric().manifest_json(), async {
            fabric::fetch_manifest(vanilla_version).await
        })
        .await?;
        if let Some(p) = progress {
            p.spinner_done("Fabric manifest");
        }

        let tag = manifest.get_loader_tag(loader_version)?;

        if let Some(p) = progress {
            p.spinner("Fetching Fabric metadata...");
        }
        let meta = VersionMeta::load_or(&paths.fabric().meta_json(), async {
            fabric::fetch_meta(vanilla_version, &tag).await
        })
        .await?;
        if let Some(p) = progress {
            p.spinner_done("Fabric metadata");
        }

        let fabric = Version::parse(meta, paths).await?;
        // Fabric profile JSONs declare `inheritsFrom`; reject a mismatch instead
        // of installing a loader built for another Minecraft version.
        fabric.ensure_inherits_from(vanilla_version)?;
        version.merge(fabric);

        Installer::download_version(&version, paths, progress).await?;
        Ok(version)
    }
}
