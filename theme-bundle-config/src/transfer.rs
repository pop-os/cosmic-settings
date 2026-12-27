//! A look written out as one zip, and read back in.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use appstream::xmltree::{Element, EmitterConfig, XMLNode};
use cosmic_config::{Config, ConfigGet, ConfigSet};
use cosmic_theme::{DEFAULT_FONT_FAMILY, DEFAULT_ICON_THEME, FontConfig, Theme, ThemeBuilder};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use crate::{
    DEFAULT_PACKAGE_PREFIX, DEFAULT_PACKAGE_VERSION, Error, Mode, Package, Part, Store,
    interface_key, is_slug, neutral_builder, neutral_theme, read, rename, version_of,
};

const METAINFO_SUFFIX: &str = ".metainfo.xml";
pub const VERSION: u64 = 1;
pub const CONFIG_ROOT: &str = "config";
pub const DATA_ROOT: &str = "data";

const META_FORMAT: &str = "x-cosmic-format";
const META_VERSION: &str = "x-cosmic-version";
const META_SLUG: &str = "x-cosmic-slug";
const META_MODE: &str = "x-cosmic-mode";
const META_PARTS: &str = "x-cosmic-parts";
const META_ASSETS: &str = "x-cosmic-assets";

const OPTIONAL_KEYS: [&str; 4] = ["icon_theme", "cursor_theme", "font", "mono_font"];

/// Bundle fonts share one fixed directory.
/// Adding or removing an entry straight in `fonts` changes its mtime,
/// which makes fontconfig rescan every font there in all apps.
const FONT_DIR: &str = "fonts/cosmic-theme-bundles";

const MAX_DEPTH: usize = 64;
const MAX_PATH: usize = 1024;
const MAX_ASSET_ID: usize = 140;

/// A bundle written out as one file.
#[derive(Debug, Clone, PartialEq)]
pub struct Manifest {
    pub version: u64,
    /// The package identity.
    pub package_id: String,
    /// The package release version.
    pub package_version: String,
    /// The local config slug.
    pub slug: String,
    pub name: String,
    pub mode: Mode,
    /// The parts carried.
    pub parts: Vec<Part>,
    pub assets: Vec<Asset>,
}

/// A file the look needs, and what it is for.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Asset {
    /// The unique asset identity.
    #[serde(default)]
    pub id: String,
    pub kind: AssetKind,
    /// Where it sits in the archive.
    pub path: String,
    /// What the look calls it.
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum AssetKind {
    Wallpaper,
    IconTheme,
    CursorTheme,
    Font,
}

impl Manifest {
    fn to_xml(&self) -> Result<Vec<u8>, Error> {
        let mut component = Element::new("component");
        component
            .attributes
            .insert("type".to_owned(), "generic".to_owned());
        component
            .children
            .push(XMLNode::Element(text_element("id", &self.package_id)));
        component
            .children
            .push(XMLNode::Element(text_element("name", &self.name)));
        component.children.push(XMLNode::Element(text_element(
            "summary",
            "Cosmic theme bundle",
        )));
        let mut description = Element::new("description");
        description.children.push(XMLNode::Element(text_element(
            "p",
            "A COSMIC theme bundle carrying the complete look for one mode: the theme, its builder settings, and the background it is shown with.",
        )));
        component.children.push(XMLNode::Element(description));
        component.children.push(XMLNode::Element(text_element(
            "metadata_license",
            "CC0-1.0",
        )));

        let mut icon = text_element("icon", "preferences-other-symbolic");
        icon.attributes
            .insert("type".to_owned(), "stock".to_owned());
        component.children.push(XMLNode::Element(icon));

        let assets = ron::ser::to_string(&self.assets)
            .map_err(|err| Error::Archive(format!("assets: {err}")))?;
        let parts: Vec<&str> = self.parts.iter().map(|part| part.suffix()).collect();
        let mut metadata = Element::new("custom");
        for (key, value) in [
            (META_FORMAT, self.version.to_string()),
            (META_VERSION, self.package_version.clone()),
            (META_SLUG, self.slug.clone()),
            (META_MODE, self.mode.name().to_owned()),
            (META_PARTS, parts.join(",")),
            (META_ASSETS, assets),
        ] {
            metadata
                .children
                .push(XMLNode::Element(metadata_value(key, &value)));
        }
        component.children.push(XMLNode::Element(metadata));

        let mut bytes = Vec::new();
        component
            .write_with_config(&mut bytes, EmitterConfig::new().perform_indent(true))
            .map_err(|err| Error::Archive(format!("appstream: {err}")))?;
        Ok(bytes)
    }

    fn from_xml(bytes: &[u8]) -> Result<Self, Error> {
        let element =
            Element::parse(bytes).map_err(|err| Error::Archive(format!("appstream: {err}")))?;
        let component = appstream::Component::try_from(&element)
            .map_err(|err| Error::Archive(format!("appstream: {err}")))?;
        let custom = element.get_child("custom");
        let value = |key: &str| -> Option<String> {
            let custom = custom?;
            for child in &custom.children {
                let XMLNode::Element(value) = child else {
                    continue;
                };
                if value.attributes.get("key").map(String::as_str) != Some(key) {
                    continue;
                }
                return value.get_text().map(|text| text.to_string());
            }
            None
        };

        let version = value(META_FORMAT)
            .ok_or_else(|| Error::Archive("the manifest names no format version".to_owned()))?
            .parse()
            .map_err(|_| Error::Archive("the manifest has an invalid format version".to_owned()))?;
        let package_id = component.id.0.clone();
        let package_version =
            value(META_VERSION).unwrap_or_else(|| DEFAULT_PACKAGE_VERSION.to_owned());
        let slug = value(META_SLUG)
            .or_else(|| {
                let id = package_id.as_str();
                id.strip_prefix(DEFAULT_PACKAGE_PREFIX)
                    .or_else(|| id.rsplit('.').next())
                    .map(str::to_owned)
            })
            .filter(|slug| !slug.is_empty())
            .ok_or_else(|| Error::Archive("the manifest names no bundle slug".to_owned()))?;
        let name = component
            .name
            .get_default()
            .cloned()
            .unwrap_or_else(|| slug.clone());
        let mode = match value(META_MODE).as_deref() {
            Some("dark") => Mode::Dark,
            Some("light") => Mode::Light,
            _ => {
                return Err(Error::Archive(
                    "the manifest names no bundle mode".to_owned(),
                ));
            }
        };

        let mut parts = Vec::new();
        let stored_parts = value(META_PARTS).unwrap_or_default();
        for part in stored_parts.split(',') {
            parts.push(match part {
                "Theme" => Part::Theme,
                "Builder" => Part::Builder,
                "Background" => Part::Background,
                _ => {
                    return Err(Error::Archive(format!(
                        "the manifest names an unknown part: {part}"
                    )));
                }
            });
        }
        if parts.is_empty() {
            return Err(Error::Archive("the manifest names no parts".to_owned()));
        }

        let assets = match value(META_ASSETS) {
            Some(text) => {
                ron::from_str(&text).map_err(|err| Error::Archive(format!("assets: {err}")))?
            }
            None => Vec::new(),
        };

        Ok(Self {
            version,
            package_id,
            package_version,
            slug,
            name,
            mode,
            parts,
            assets,
        })
    }
}

fn text_element(name: &str, text: &str) -> Element {
    let mut element = Element::new(name);
    element.children.push(XMLNode::Text(text.to_owned()));
    element
}

fn metadata_value(key: &str, value: &str) -> Element {
    let mut element = Element::new("value");
    element.attributes.insert("key".to_owned(), key.to_owned());
    element.children.push(XMLNode::Text(value.to_owned()));
    element
}

impl Store {
    pub fn export_live_archive(&self, mode: Mode, path: &Path) -> Result<Manifest, Error> {
        let theme = read::<Theme>(&self.live_config(Part::Theme, mode)?)?;
        let live_name = crate::store_name(&theme, mode);
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        let candidate = if path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
        {
            path.file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or(file_name)
        } else {
            file_name
        };
        let name = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .filter(|stem| !stem.is_empty())
            .map_or_else(|| live_name.clone(), str::to_owned);
        let active = self.find_active(mode).ok().flatten();
        let (name, slug, package) = if is_bundle_id(candidate) {
            let name = active
                .as_ref()
                .map_or_else(|| live_name.clone(), |bundle| bundle.name.clone());
            let slug = active
                .as_ref()
                .map_or_else(|| crate::slugify(&name), |bundle| bundle.slug.clone());
            let version = active
                .as_ref()
                .and_then(|bundle| bundle.package.as_ref())
                .map_or_else(
                    || DEFAULT_PACKAGE_VERSION.to_owned(),
                    |package| package.version.clone(),
                );
            (
                name,
                slug,
                Package {
                    package_id: candidate.to_owned(),
                    version,
                },
            )
        } else {
            if candidate.split('.').count() >= 3 {
                tracing::warn!(
                    name = candidate,
                    "the export name is not a valid bundle ID, so the default prefix is used"
                );
            }
            let slug = crate::slugify(&name);
            let package = active
                .as_ref()
                .and_then(|bundle| bundle.package.clone())
                .unwrap_or_else(|| Package {
                    package_id: format!("{DEFAULT_PACKAGE_PREFIX}{slug}"),
                    version: DEFAULT_PACKAGE_VERSION.to_owned(),
                });
            (name, slug, package)
        };

        self.export_tree(
            |part| Self::bundle_id(&slug, part),
            |part| part.live_id(mode).to_owned(),
            &package,
            &name,
            &slug,
            mode,
            &theme,
            path,
        )
    }

    /// Export the live look under an explicit package identity.
    pub(crate) fn export_live_archive_as(
        &self,
        mode: Mode,
        path: &Path,
        name: &str,
        slug: &str,
        package: &Package,
    ) -> Result<Manifest, Error> {
        let theme = read::<Theme>(&self.live_config(Part::Theme, mode)?)?;
        self.export_tree(
            |part| Self::bundle_id(slug, part),
            |part| part.live_id(mode).to_owned(),
            package,
            name,
            slug,
            mode,
            &theme,
            path,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn export_tree(
        &self,
        id: impl Fn(Part) -> String,
        source_id: impl Fn(Part) -> String,
        package: &Package,
        name: &str,
        slug: &str,
        mode: Mode,
        theme: &Theme,
        path: &Path,
    ) -> Result<Manifest, Error> {
        if !is_slug(slug) {
            return Err(Error::Slug(slug.to_owned()));
        }
        let package_id = &package.package_id;
        let package_version = &package.version;
        if !crate::is_package_id(package_id) {
            return Err(Error::Archive(format!(
                "the bundle names an invalid package id: {package_id:.64}"
            )));
        }
        if package_version.trim().is_empty() {
            return Err(Error::Archive(
                "the bundle names no package version".to_owned(),
            ));
        }

        let mut assets = Assets {
            slug: slug.to_owned(),
            package_id: package_id.to_owned(),
            ..Assets::default()
        };
        let icon_asset = (icontheme_is_custom(theme)
            && icon_theme_dir(&theme.icon_theme).is_some())
        .then(|| assets.reserve_id(format!("{package_id}.icons")));
        // A cursor theme that is the same as the icon theme
        let cursor_asset = theme
            .cursor_theme
            .as_deref()
            .filter(|name| cursor_theme_dir(name).is_some())
            .map(|name| match &icon_asset {
                Some(icon_asset) if name == theme.icon_theme => icon_asset.clone(),
                _ => assets.reserve_id(format!("{package_id}.cursors")),
            });

        let mut exported_theme = neutral_theme(theme);
        let builder = self
            .config(&source_id(Part::Builder), Part::Builder.version())
            .ok()
            .and_then(|config| {
                read::<ThemeBuilder>(&config)
                    .map_err(|why| {
                        tracing::warn!(?why, "failed to read theme builder; using defaults")
                    })
                    .ok()
            })
            .unwrap_or_else(|| {
                if theme.is_dark {
                    ThemeBuilder::dark()
                } else {
                    ThemeBuilder::light()
                }
            });
        let mut exported_builder = neutral_builder(&builder);
        if let Some(icon_asset) = &icon_asset {
            exported_theme.icon_theme.clone_from(icon_asset);
            exported_builder.icon_theme.clone_from(icon_asset);
        }
        if let Some(cursor_asset) = &cursor_asset {
            exported_theme.cursor_theme = Some(cursor_asset.clone());
            exported_builder.cursor_theme = Some(cursor_asset.clone());
        }

        let mut parts = Vec::new();
        let mut configs = Vec::new();
        for part in Part::ALL {
            let id = id(part);
            let source = source_id(part);
            let versions = versions_in(&self.cosmic_dir.join(&source))?;

            let found = versions
                .into_iter()
                .find(|(version, _)| *version == part.version());
            let (version, dir) = match found {
                Some(found) => found,
                None if part == Part::Builder => (Part::Builder.version(), PathBuf::new()),
                None => continue,
            };
            parts.push(part);

            let exported_base: Option<Vec<u8>> = match part {
                Part::Theme => Some(serialize_base(&exported_theme)?),
                Part::Builder => Some(serialize_base(&exported_builder)?),
                Part::Background => None,
            };

            let keys = if dir.as_os_str().is_empty() {
                Vec::new()
            } else {
                key_files(&dir)?
            };

            let outputs: Vec<String> = keys
                .iter()
                .find(|(key, _)| key == "backgrounds")
                .and_then(|(_, bytes)| ron::from_str(String::from_utf8_lossy(bytes).as_ref()).ok())
                .unwrap_or_default();

            let mut exported_all = None;
            let mut background_base = None;
            let mut output_backgrounds = Vec::new();

            for (key, bytes) in keys {
                if interface_key(&key) {
                    continue;
                }
                if part == Part::Theme && is_default_key(&key, &bytes) {
                    continue;
                }
                if part == Part::Background {
                    if key == "same-on-all" || key == "backgrounds" {
                        continue;
                    }
                    if key == "base" {
                        background_base = Some(bytes);
                        continue;
                    }
                    if let Some(output) = key.strip_prefix("output.") {
                        if let Ok(entry) = ron::from_str::<cosmic_bg_config::Entry>(
                            &String::from_utf8_lossy(&bytes),
                        ) {
                            output_backgrounds.push((output.to_owned(), entry));
                        }
                        continue;
                    }
                }
                if key == "base" {
                    continue;
                }
                let bytes = if let Some(icon_asset) = &icon_asset
                    && matches!(part, Part::Theme | Part::Builder)
                    && key == "icon_theme"
                {
                    ron::ser::to_string(icon_asset)
                        .map(String::into_bytes)
                        .map_err(|err| Error::Archive(format!("icon theme: {err}")))?
                } else if let Some(cursor_asset) = &cursor_asset
                    && matches!(part, Part::Theme | Part::Builder)
                    && key == "cursor_theme"
                {
                    ron::ser::to_string(&Some(cursor_asset))
                        .map(String::into_bytes)
                        .map_err(|err| Error::Archive(format!("cursor theme: {err}")))?
                } else {
                    bytes
                };
                let bytes = match part {
                    Part::Background => {
                        let rewritten = assets.background(&key, bytes)?;
                        if key == "all" {
                            exported_all = Some(rewritten);
                            continue;
                        }
                        rewritten
                    }
                    _ => bytes,
                };
                configs.push((format!("{CONFIG_ROOT}/cosmic/{id}/v{version}/{key}"), bytes));
            }

            let mut background = exported_all;
            if part == Part::Background
                && background.is_none()
                && let Some(bytes) = background_base
            {
                let bytes = assets.background("base", bytes)?;
                background = Some(bytes);
            }

            if part == Part::Background
                && background.is_none()
                && let Some((output, entry)) = output_background(&outputs, &output_backgrounds)
            {
                let output = output.clone();
                let bytes = assets.background_entry("base", entry.clone())?;
                tracing::warn!(%output, "exporting an output background as the default");
                background = Some(bytes);
            }

            if part == Part::Background && background.is_some() {
                let bytes = ron::ser::to_string(&true)
                    .map(String::into_bytes)
                    .map_err(|err| Error::Archive(format!("same-on-all: {err}")))?;
                configs.push((
                    format!("{CONFIG_ROOT}/cosmic/{id}/v{version}/same-on-all"),
                    bytes,
                ));
            }

            let base = match part {
                Part::Background => background,
                _ => exported_base.clone(),
            };

            if let Some(base) = base {
                configs.push((format!("{CONFIG_ROOT}/cosmic/{id}/v{version}/base"), base));
            }
        }

        if let Some(icon_asset) = &icon_asset {
            assets.icon_theme(icon_asset, &theme.icon_theme);
        }
        if let Some(cursor_asset) = &cursor_asset
            && Some(cursor_asset) != icon_asset.as_ref()
            && let Some(name) = &theme.cursor_theme
        {
            assets.cursor_theme(cursor_asset, name);
        }
        if theme.font.family != DEFAULT_FONT_FAMILY
            || theme.mono_font.family != cosmic_theme::DEFAULT_MONOSPACE_FONT_FAMILY
        {
            let index = FontIndex::new();
            assets.font(&index, &theme.font, DEFAULT_FONT_FAMILY);
            assets.font(
                &index,
                &theme.mono_font,
                cosmic_theme::DEFAULT_MONOSPACE_FONT_FAMILY,
            );
        }

        if let Some(asset) = assets.records.iter().find(|asset| !is_asset_id(&asset.id)) {
            return Err(Error::Archive(format!(
                "the bundle names an invalid asset id: {:.64}",
                asset.id
            )));
        }
        let manifest = Manifest {
            version: VERSION,
            package_id: package_id.to_owned(),
            package_version: package_version.to_owned(),
            slug: slug.to_owned(),
            name: name.to_owned(),
            mode,
            parts,
            assets: assets.records.clone(),
        };
        write_archive(path, &manifest, &configs, &assets.files)
    }

    pub fn import_archive(&self, path: &Path, name: Option<&str>) -> Result<crate::Bundle, Error> {
        self.import_archive_with_assets(path, name, true)
    }

    /// Import an archive, optionally skipping icon/font assets.
    pub(crate) fn import_archive_with_assets(
        &self,
        path: &Path,
        name: Option<&str>,
        look_assets: bool,
    ) -> Result<crate::Bundle, Error> {
        let file = File::open(path).map_err(|err| Error::Io(path.to_path_buf(), err))?;
        let mut archive = ZipArchive::new(file)?;
        let manifest = read_manifest(&mut archive)?;
        if manifest.version != VERSION {
            return Err(Error::Archive(format!(
                "the archive is format v{}, this build supports v{VERSION}",
                manifest.version
            )));
        }
        if !is_slug(&manifest.slug) {
            return Err(Error::Archive(format!(
                "the archive names a slug a bundle cannot have: {:.64}",
                manifest.slug
            )));
        }
        if !crate::is_package_id(&manifest.package_id) {
            return Err(Error::Archive(format!(
                "the archive names an invalid package id: {:.64}",
                manifest.package_id
            )));
        }
        if manifest.package_version.trim().is_empty() {
            return Err(Error::Archive(
                "the archive names no package version".to_owned(),
            ));
        }
        let data = xdg::BaseDirectories::new()
            .get_data_home()
            .ok_or(Error::NoDataDir)?;
        fs::create_dir_all(&data).map_err(|err| Error::Io(data.clone(), err))?;
        let temp = tempfile::Builder::new()
            .prefix(".cosmic-theme-import-")
            .tempdir_in(&data)
            .map_err(|err| Error::Io(data.clone(), err))?;
        extract(&mut archive, temp.path())?;

        let source_root = temp.path().join(CONFIG_ROOT);
        let source = source_root.join("cosmic");
        let theme = source.join(Self::bundle_id(&manifest.slug, Part::Theme));
        if source_version(&theme, Part::Theme.version())?.is_none() {
            return Err(Error::Archive("the archive carries no theme".to_owned()));
        }

        let avoid = self.reserved_names();
        let (name, slug) =
            self.unique_name_avoiding(name.unwrap_or(manifest.name.as_str()), &avoid)?;
        if self.system_bundle(&slug).is_ok() {
            return Err(Error::SystemBundle(slug));
        }
        let package_id = self.unique_package_id(&manifest.package_id)?;

        let mut used = BTreeSet::new();
        let mut plans = Vec::new();
        let mut wallpaper_paths = Vec::new();
        // "archived id" to "installed id", for theme keys that name an asset
        let mut theme_ids = Vec::new();
        for asset in &manifest.assets {
            if !look_assets && asset.kind != AssetKind::Wallpaper {
                continue;
            }
            let Some(source) = asset_source(temp.path(), asset) else {
                return Err(Error::Archive(format!(
                    "the archive names an asset it does not carry: {}",
                    asset.path
                )));
            };
            let base = asset_base_id(&package_id, asset);
            let (target, id) = match asset.kind {
                AssetKind::Wallpaper => {
                    let id = unique_installed_id(&data.join("cosmic"), &base, &used);
                    used.insert(id.clone());
                    (data.join("cosmic").join(&id), id)
                }
                AssetKind::IconTheme | AssetKind::CursorTheme => {
                    let id = unique_installed_id(&data.join("icons"), &base, &used);
                    used.insert(id.clone());
                    theme_ids.push((asset.id.clone(), id.clone()));
                    (data.join("icons").join(&id), id)
                }
                AssetKind::Font => {
                    let fonts = font_dir(&receipt_dir(self), &data)?;
                    let id = unique_installed_id(&fonts, &base, &used);
                    used.insert(id.clone());
                    (fonts.join(&id), id)
                }
            };
            if asset.kind == AssetKind::Wallpaper {
                wallpaper_paths.push((PathBuf::from(&asset.path), target.clone()));
            }
            plans.push(AssetPlan {
                source,
                target,
                installed: InstalledAsset {
                    id,
                    kind: asset.kind,
                },
            });
        }

        if let Some(plan) = plans.iter().find(|plan| !is_asset_id(&plan.installed.id)) {
            return Err(Error::Archive(format!(
                "the archive names an invalid asset id: {:.64}",
                plan.installed.id
            )));
        }

        let icon_id = plans
            .iter()
            .find(|plan| plan.installed.kind == AssetKind::IconTheme)
            .map(|plan| plan.installed.id.clone());

        let installed = (|| -> Result<crate::Bundle, Error> {
            save_receipt(
                self,
                &Receipt {
                    package_id: package_id.clone(),
                    package_version: manifest.package_version.clone(),
                    slug: slug.clone(),
                    assets: plans.iter().map(|plan| plan.installed.clone()).collect(),
                },
            )?;

            for plan in &plans {
                install_asset(plan)?;
            }

            for part in Part::ALL {
                let id = Self::bundle_id(&manifest.slug, part);
                let Some(version) = source_version(&source.join(&id), part.version())? else {
                    continue;
                };
                let from = Config::with_custom_path(&id, version, source_root.clone())?;
                let to = self.bundle_config(&slug, part)?;
                self.copy_part(&from, &to, part)?;
            }

            if let Some(icon_id) = &icon_id {
                rewrite_imported_icon_theme(self, &slug, icon_id)?;
            }
            rewrite_imported_cursor_theme(self, &slug, &theme_ids)?;

            rewrite_backgrounds(self, &slug, &wallpaper_paths)?;
            self.write_imported_name(&slug, &name)?;
            self.write_package(
                &slug,
                &Package {
                    package_id: package_id.clone(),
                    version: manifest.package_version.clone(),
                },
            )?;
            self.bundle(&slug)
        })();

        if let Err(err) = installed {
            cleanup_import(self, &slug, &plans);
            return Err(err);
        }

        installed
    }

    /// Name a copied-in or renamed bundle.
    pub(crate) fn write_imported_name(&self, slug: &str, name: &str) -> Result<(), Error> {
        self.rename_stored(slug, name)
    }
}

fn cleanup_import(store: &Store, slug: &str, plans: &[AssetPlan]) {
    for part in Part::ALL {
        let _ = crate::remove_dir(&store.bundle_config_dir(slug, part));
    }
    for plan in plans {
        let _ = crate::remove_dir(&plan.target);
    }
    let _ = store.remove_package(slug);
    let _ = fs::remove_file(receipt_path(store, slug));
}

/// The assets a bundle owns after installation.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct Receipt {
    package_id: String,
    package_version: String,
    slug: String,
    assets: Vec<InstalledAsset>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct InstalledAsset {
    id: String,
    kind: AssetKind,
}

fn receipt_dir(store: &Store) -> PathBuf {
    store.state_dir().join("theme-bundles")
}

fn receipt_path(store: &Store, slug: &str) -> PathBuf {
    receipt_dir(store).join(format!("{slug}.ron"))
}

/// The bundle font directory.
/// Creates the font directory for all bundles.
/// If a bundle has already installed its font in the root of `fonts` it will
/// move it to the new `FONT_DIR`.
fn font_dir(receipts: &Path, data: &Path) -> Result<PathBuf, Error> {
    let dir = data.join(FONT_DIR);
    if dir.exists() {
        return Ok(dir);
    }
    fs::create_dir_all(&dir).map_err(|err| Error::Io(dir.clone(), err))?;

    for entry in fs::read_dir(receipts).into_iter().flatten().flatten() {
        let Some(receipt) = fs::read_to_string(entry.path())
            .ok()
            .and_then(|text| ron::from_str::<Receipt>(&text).ok())
        else {
            continue;
        };
        for asset in &receipt.assets {
            if asset.kind != AssetKind::Font || !owns_asset(&receipt.package_id, asset) {
                continue;
            }
            let legacy = data.join("fonts").join(&asset.id);
            // Left in place on failure, removal still finds it there.
            if legacy.is_dir()
                && let Err(err) = fs::rename(&legacy, dir.join(&asset.id))
            {
                tracing::warn!(?legacy, %err, "failed to move bundle fonts");
            }
        }
    }
    Ok(dir)
}

fn owns_asset(package_id: &str, asset: &InstalledAsset) -> bool {
    is_asset_id(&asset.id)
        && Path::new(&asset.id).components().count() == 1
        && asset.id.starts_with(&format!("{package_id}."))
}

fn save_receipt(store: &Store, receipt: &Receipt) -> Result<(), Error> {
    let path = receipt_path(store, &receipt.slug);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| Error::Io(parent.to_path_buf(), err))?;
    }
    let text = ron::ser::to_string_pretty(receipt, ron::ser::PrettyConfig::default())
        .map_err(|err| Error::Archive(format!("receipt: {err}")))?;
    fs::write(&path, text).map_err(|err| Error::Io(path, err))
}

/// Remove the assets owned by a deleted bundle.
pub(crate) fn remove_installed_assets(store: &Store, slug: &str) -> Result<(), Error> {
    let path = receipt_path(store, slug);
    let Ok(text) = fs::read_to_string(&path) else {
        return Ok(());
    };
    let receipt =
        ron::from_str::<Receipt>(&text).map_err(|err| Error::Archive(format!("receipt: {err}")))?;
    if !is_slug(&receipt.slug) || !crate::is_package_id(&receipt.package_id) {
        return Ok(());
    }
    let data = xdg::BaseDirectories::new()
        .get_data_home()
        .ok_or(Error::NoDataDir)?;

    for asset in &receipt.assets {
        let Some(target) = installed_asset_path(&data, &receipt.package_id, &receipt.slug, asset)
        else {
            continue;
        };
        crate::remove_dir(&target)?;
        if asset.kind == AssetKind::Wallpaper {
            let legacy = data.join("cosmic").join(&receipt.slug);
            if target.starts_with(&legacy) {
                let _ = fs::remove_dir(&legacy);
            }
        }
    }

    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(Error::Io(path, err)),
    }
}

fn installed_asset_path(
    data: &Path,
    package_id: &str,
    slug: &str,
    asset: &InstalledAsset,
) -> Option<PathBuf> {
    if !owns_asset(package_id, asset) {
        return None;
    }
    Some(match asset.kind {
        AssetKind::IconTheme | AssetKind::CursorTheme => data.join("icons").join(&asset.id),
        AssetKind::Font => {
            let installed = data.join(FONT_DIR).join(&asset.id);
            let legacy = data.join("fonts").join(&asset.id);
            if installed.exists() || !legacy.exists() {
                installed
            } else {
                legacy
            }
        }
        AssetKind::Wallpaper => {
            let installed = data.join("cosmic").join(&asset.id);
            let legacy = data.join("cosmic").join(slug).join("wallpapers");
            if installed.exists() || !legacy.exists() {
                installed
            } else {
                legacy
            }
        }
    })
}

/// Where one archive asset will be installed.
#[derive(Debug)]
struct AssetPlan {
    source: PathBuf,
    target: PathBuf,
    installed: InstalledAsset,
}

fn asset_source(temp: &Path, asset: &Asset) -> Option<PathBuf> {
    let rel = Path::new(&asset.path).strip_prefix(DATA_ROOT).ok()?;
    if rel
        .components()
        .any(|component| !matches!(component, std::path::Component::Normal(_)))
    {
        return None;
    }
    let source = temp.join(DATA_ROOT).join(rel);
    source.exists().then_some(source)
}

fn asset_base_id(package_id: &str, asset: &Asset) -> String {
    let prefix = format!("{package_id}.");
    if is_asset_id(&asset.id) && asset.id.starts_with(&prefix) {
        return asset.id.clone();
    }
    match asset.kind {
        AssetKind::IconTheme => format!("{package_id}.icons"),
        AssetKind::CursorTheme => format!("{package_id}.cursors"),
        AssetKind::Font => format!(
            "{package_id}.fonts.{}",
            crate::slugify(if asset.name.is_empty() {
                "font"
            } else {
                &asset.name
            })
        ),
        AssetKind::Wallpaper => format!("{package_id}.wallpapers"),
    }
}

fn unique_installed_id(parent: &Path, base: &str, used: &BTreeSet<String>) -> String {
    let mut id = base.to_owned();
    let mut nth = 2;
    while parent.join(&id).exists() || used.contains(&id) {
        id = format!("{base}.{nth}");
        nth += 1;
    }
    id
}

fn install_asset(plan: &AssetPlan) -> Result<(), Error> {
    match plan.installed.kind {
        AssetKind::Wallpaper => {
            if plan.source.is_dir() {
                install_wallpapers(&plan.source, &plan.target)
            } else if plan.source.is_file() {
                fs::create_dir_all(&plan.target)
                    .map_err(|err| Error::Io(plan.target.clone(), err))?;
                let Some(name) = plan.source.file_name() else {
                    return Err(Error::Archive("wallpaper has no file name".to_owned()));
                };
                fs::copy(&plan.source, plan.target.join(name))
                    .map_err(|err| Error::Io(plan.target.clone(), err))?;
                Ok(())
            } else {
                Err(Error::Archive("wallpaper asset is missing".to_owned()))
            }
        }
        AssetKind::IconTheme | AssetKind::CursorTheme | AssetKind::Font => {
            if !plan.source.is_dir() {
                return Err(Error::Archive("asset is not a directory".to_owned()));
            }
            rename(&plan.source, &plan.target)
        }
    }
}

fn rewrite_imported_icon_theme(store: &Store, slug: &str, icon_id: &str) -> Result<(), Error> {
    for part in [Part::Theme, Part::Builder] {
        let config = store.bundle_config(slug, part)?;
        if config.get::<String>("icon_theme").is_ok() {
            config.set("icon_theme", icon_id)?;
        }
        match part {
            Part::Theme => {
                if let Ok(mut theme) = config.get::<Theme>(crate::BASE) {
                    theme.icon_theme = icon_id.to_owned();
                    config.set(crate::BASE, theme)?;
                }
            }
            Part::Builder => {
                if let Ok(mut builder) = config.get::<ThemeBuilder>(crate::BASE) {
                    builder.icon_theme = icon_id.to_owned();
                    config.set(crate::BASE, builder)?;
                }
            }
            Part::Background => {}
        }
    }
    Ok(())
}

/// Point the imported bundle's cursor theme at its installed asset (if it names one).
fn rewrite_imported_cursor_theme(
    store: &Store,
    slug: &str,
    theme_ids: &[(String, String)],
) -> Result<(), Error> {
    let installed = |name: &Option<String>| {
        let name = name.as_deref()?;
        theme_ids
            .iter()
            .find(|(archived, _)| archived == name)
            .map(|(_, id)| Some(id.clone()))
    };
    for part in [Part::Theme, Part::Builder] {
        let config = store.bundle_config(slug, part)?;
        if let Ok(name) = config.get::<Option<String>>("cursor_theme")
            && let Some(id) = installed(&name)
        {
            config.set("cursor_theme", id)?;
        }
        match part {
            Part::Theme => {
                if let Ok(mut theme) = config.get::<Theme>(crate::BASE)
                    && let Some(id) = installed(&theme.cursor_theme)
                {
                    theme.cursor_theme = id;
                    config.set(crate::BASE, theme)?;
                }
            }
            Part::Builder => {
                if let Ok(mut builder) = config.get::<ThemeBuilder>(crate::BASE)
                    && let Some(id) = installed(&builder.cursor_theme)
                {
                    builder.cursor_theme = id;
                    config.set(crate::BASE, builder)?;
                }
            }
            Part::Background => {}
        }
    }
    Ok(())
}

/// The files a bundle carries, and where they go.
#[derive(Debug, Default)]
struct Assets {
    slug: String,
    package_id: String,
    wallpaper_asset: bool,
    /// Source files and their archive paths.
    files: BTreeMap<PathBuf, String>,
    /// What the manifest lists.
    records: Vec<Asset>,
    /// IDs reserved for assets that have not been recorded yet.
    reserved: BTreeSet<String>,
    /// The archive paths already given out.
    taken: BTreeSet<String>,
}

impl Assets {
    fn unique_id(&mut self, base: String) -> String {
        if !self.records.iter().any(|asset| asset.id == base) && !self.reserved.contains(&base) {
            return base;
        }
        let mut nth = 2;
        loop {
            let candidate = format!("{base}.{nth}");
            if !self.records.iter().any(|asset| asset.id == candidate)
                && !self.reserved.contains(&candidate)
            {
                return candidate;
            }
            nth += 1;
        }
    }

    fn reserve_id(&mut self, base: String) -> String {
        let id = self.unique_id(base);
        self.reserved.insert(id.clone());
        id
    }

    fn place(&mut self, source: &Path, wanted: String) -> String {
        if let Some(placed) = self.files.get(source) {
            return placed.clone();
        }
        let mut placed = wanted.clone();
        let mut nth = 2;
        while self.taken.contains(&placed) {
            placed = numbered(&wanted, nth);
            nth += 1;
        }
        if nth > 2 {
            tracing::warn!(
                source = %source.display(),
                wanted = %wanted,
                placed = %placed,
                "two assets want the same archive path",
            );
        }
        self.taken.insert(placed.clone());
        self.files.insert(source.to_path_buf(), placed.clone());
        placed
    }

    fn carry_tree(&mut self, dir: &Path, root: &str) {
        let mut sources = Vec::new();
        collect(dir, &mut sources);
        sources.sort();
        for (source, rel) in sources {
            self.place(&source, format!("{root}/{rel}"));
        }
    }

    fn background(&mut self, key: &str, bytes: Vec<u8>) -> Result<Vec<u8>, Error> {
        let Ok(entry) = ron::from_str::<cosmic_bg_config::Entry>(&String::from_utf8_lossy(&bytes))
        else {
            return Ok(bytes);
        };
        self.background_entry(key, entry)
    }

    fn background_entry(
        &mut self,
        key: &str,
        mut entry: cosmic_bg_config::Entry,
    ) -> Result<Vec<u8>, Error> {
        entry.output = "all".to_owned();
        if let cosmic_bg_config::Source::Path(path) = &entry.source {
            if let Some(place) = self.wallpaper(path) {
                entry.source = cosmic_bg_config::Source::Path(PathBuf::from(place));
            } else {
                tracing::warn!(
                    key,
                    wallpaper = %path.display(),
                    "a wallpaper could not be carried"
                );
            }
        }
        ron::ser::to_string_pretty(&entry, ron::ser::PrettyConfig::default())
            .map(String::into_bytes)
            .map_err(|err| Error::Archive(format!("background: {err}")))
    }

    fn wallpaper(&mut self, path: &Path) -> Option<String> {
        let root = format!("{DATA_ROOT}/cosmic/{}/wallpapers", self.slug);
        if !path.is_file() && !path.is_dir() {
            return None;
        }
        if !self.wallpaper_asset {
            self.wallpaper_asset = true;
            self.records.push(Asset {
                id: format!("{}.wallpapers", self.package_id),
                kind: AssetKind::Wallpaper,
                path: root.clone(),
                name: self.slug.clone(),
            });
        }
        if path.is_file() {
            let name = path.file_name()?.to_str()?;
            return Some(self.place(path, format!("{root}/{name}")));
        }
        self.carry_tree(path, &root);
        Some(root)
    }

    fn icon_theme(&mut self, id: &str, name: &str) {
        let Some(dir) = icon_theme_dir(name) else {
            return;
        };
        let root = format!("{DATA_ROOT}/icons/{id}");
        self.carry_tree(&dir, &root);
        self.records.push(Asset {
            id: id.to_owned(),
            kind: AssetKind::IconTheme,
            path: root,
            name: name.to_owned(),
        });
    }

    fn cursor_theme(&mut self, id: &str, name: &str) {
        let Some(dir) = cursor_theme_dir(name) else {
            return;
        };
        let root = format!("{DATA_ROOT}/icons/{id}");
        self.carry_tree(&dir, &root);
        self.records.push(Asset {
            id: id.to_owned(),
            kind: AssetKind::CursorTheme,
            path: root,
            name: name.to_owned(),
        });
    }

    fn font(&mut self, index: &FontIndex, config: &FontConfig, default: &str) {
        if config.family == default {
            return;
        }
        let files = index.family(&config.family);
        if files.is_empty() {
            return;
        }
        let base = format!(
            "{}.fonts.{}",
            self.package_id,
            crate::slugify(&config.family)
        );
        let id = self.unique_id(base);
        let root = format!("{DATA_ROOT}/fonts/{id}");
        for file in files {
            let Some(name) = file.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            self.place(&file, format!("{root}/{name}"));
        }
        self.records.push(Asset {
            id,
            kind: AssetKind::Font,
            path: root,
            name: config.family.clone(),
        });
    }
}

/// The installed faces, by family.
#[derive(Debug)]
struct FontIndex(fontdb::Database);

impl FontIndex {
    fn new() -> Self {
        let mut database = fontdb::Database::new();
        database.load_system_fonts();
        Self(database)
    }

    /// Every file of a family.
    fn family(&self, family: &str) -> Vec<PathBuf> {
        let mut files = BTreeSet::new();
        for face in self.0.faces() {
            let named = face
                .families
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case(family));
            if !named {
                continue;
            }
            if let fontdb::Source::File(path) = &face.source
                && path.is_file()
            {
                files.insert(path.clone());
            }
        }
        files.into_iter().collect()
    }
}

fn is_default_key(key: &str, bytes: &[u8]) -> bool {
    if !OPTIONAL_KEYS.contains(&key) {
        return false;
    }
    let bytes = String::from_utf8_lossy(bytes);
    match key {
        "icon_theme" => {
            ron::from_str::<String>(&bytes).is_ok_and(|name| name == DEFAULT_ICON_THEME)
        }
        "cursor_theme" => ron::from_str::<Option<String>>(&bytes).is_ok_and(|name| name.is_none()),
        "font" => {
            ron::from_str::<FontConfig>(&bytes).is_ok_and(|font| font == FontConfig::default())
        }
        "mono_font" => {
            ron::from_str::<FontConfig>(&bytes).is_ok_and(|font| font == FontConfig::monospace())
        }
        _ => false,
    }
}

/// Pick the per-output background to carry as the bundle's default.
fn output_background<'a>(
    outputs: &[String],
    backgrounds: &'a [(String, cosmic_bg_config::Entry)],
) -> Option<&'a (String, cosmic_bg_config::Entry)> {
    outputs
        .iter()
        .find_map(|output| backgrounds.iter().find(|(name, _)| name == output))
        .or_else(|| backgrounds.first())
}

/// Write the manifest, the config trees, and the files the look needs.
fn write_archive(
    path: &Path,
    manifest: &Manifest,
    configs: &[(String, Vec<u8>)],
    files: &BTreeMap<PathBuf, String>,
) -> Result<Manifest, Error> {
    let file = File::create(path).map_err(|err| Error::Io(path.to_path_buf(), err))?;
    let mut zip = ZipWriter::new(file);
    let text = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .unix_permissions(0o644);
    let binary = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Stored)
        .unix_permissions(0o644);

    let written = (|| {
        zip.start_file(format!("{}{METAINFO_SUFFIX}", manifest.package_id), text)?;
        zip.write_all(&manifest.to_xml()?)
            .map_err(|err| Error::Io(path.to_path_buf(), err))?;
        for (name, bytes) in configs {
            zip.start_file(name.as_str(), text)?;
            zip.write_all(bytes)
                .map_err(|err| Error::Io(path.to_path_buf(), err))?;
        }
        for (source, name) in files {
            let mut from = File::open(source).map_err(|err| Error::Io(source.clone(), err))?;
            zip.start_file(name.as_str(), binary)?;
            io::copy(&mut from, &mut zip).map_err(|err| Error::Io(source.clone(), err))?;
        }
        zip.finish()?;
        Ok::<(), Error>(())
    })();
    if let Err(err) = written {
        let _ = fs::remove_file(path);
        return Err(err);
    }
    Ok(manifest.clone())
}

/// The name an archive says its look carries.
pub fn archive_name(path: &Path) -> Result<String, Error> {
    let file = File::open(path).map_err(|err| Error::Io(path.to_path_buf(), err))?;
    let mut archive = ZipArchive::new(file)?;
    Ok(read_manifest(&mut archive)?.name)
}

fn read_manifest(archive: &mut ZipArchive<File>) -> Result<Manifest, Error> {
    let mut found_name: Option<String> = None;
    for result in archive.file_names() {
        let name = result.map_err(|why| {
            Error::Archive(format!("the archive contains a malformed file: {why:?}"))
        })?;

        if !name.contains('/') && name.ends_with(METAINFO_SUFFIX) {
            found_name = Some(String::from(name));
            break;
        }
    }

    let name = found_name.ok_or_else(|| {
        Error::Archive(format!(
            "the archive holds no root *{METAINFO_SUFFIX} metadata file"
        ))
    })?;

    let mut entry = archive.by_name(&name)?;
    let mut bytes = Vec::new();
    entry
        .by_ref()
        .take(1_000_000)
        .read_to_end(&mut bytes)
        .map_err(|err| Error::Io(PathBuf::from(name), err))?;
    Manifest::from_xml(&bytes)
}

fn extract(archive: &mut ZipArchive<File>, into: &Path) -> Result<(), Error> {
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        let Some(name) = entry.enclosed_name() else {
            return Err(Error::Archive(format!(
                "the archive holds a path that leaves it: {:?}",
                entry.name()
            )));
        };
        if entry.is_symlink() {
            return Err(Error::Archive(format!(
                "the archive holds a symlink, which is not accepted: {:?}",
                entry.name()
            )));
        }
        let depth = name.components().count();
        let length = name.as_os_str().len();
        if depth > MAX_DEPTH || length > MAX_PATH {
            return Err(Error::Archive(format!(
                "the archive holds a path that is too deep or too long: {depth} deep, {length} bytes"
            )));
        }
        let target = into.join(&name);
        if entry.is_dir() {
            fs::create_dir_all(&target).map_err(|err| Error::Io(target, err))?;
            continue;
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|err| Error::Io(parent.to_path_buf(), err))?;
        }
        let mut out = File::create(&target).map_err(|err| Error::Io(target, err))?;
        io::copy(&mut entry, &mut out).map_err(|err| Error::Io(into.to_path_buf(), err))?;
    }
    Ok(())
}

/// Point a copied-in bundle's backgrounds at its installed wallpapers.
fn rewrite_backgrounds(
    store: &Store,
    slug: &str,
    wallpapers: &[(PathBuf, PathBuf)],
) -> Result<(), Error> {
    let id = crate::bundle_id(slug, Part::Background);
    for (version, dir) in versions_in(&store.bundle_config_dir(slug, Part::Background))? {
        let config = Config::new(&id, version)?;
        for (key, bytes) in key_files(&dir)? {
            let Ok(mut entry) =
                ron::from_str::<cosmic_bg_config::Entry>(&String::from_utf8_lossy(&bytes))
            else {
                continue;
            };
            let cosmic_bg_config::Source::Path(path) = &entry.source else {
                continue;
            };
            let Some(installed) = installed_path(path, wallpapers) else {
                continue;
            };
            entry.source = cosmic_bg_config::Source::Path(installed);
            config.set(&key, &entry)?;
        }
    }
    Ok(())
}

/// Where an archive path lands once installed.
fn installed_path(archive: &Path, wallpapers: &[(PathBuf, PathBuf)]) -> Option<PathBuf> {
    wallpapers
        .iter()
        .filter_map(|(source, target)| {
            archive
                .strip_prefix(source)
                .ok()
                .map(|relative| (source, target, relative))
        })
        .max_by_key(|(source, _, _)| source.as_os_str().len())
        .map(|(_, target, relative)| target.join(relative))
}

fn serialize_base<T: serde::Serialize>(value: &T) -> Result<Vec<u8>, Error> {
    ron::ser::to_string_pretty(value, ron::ser::PrettyConfig::default())
        .map(String::into_bytes)
        .map_err(|err| Error::Archive(format!("base: {err}")))
}

/// The archive path a name is given if another file already holds it.
fn numbered(wanted: &str, nth: u32) -> String {
    let path = Path::new(wanted);
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return format!("{wanted}-{nth}");
    };
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(name);
    let numbered = match path.extension().and_then(|extension| extension.to_str()) {
        Some(extension) if !extension.is_empty() => format!("{stem}-{nth}.{extension}"),
        _ => format!("{stem}-{nth}"),
    };
    path.with_file_name(&numbered)
        .to_str()
        .map_or_else(|| format!("{wanted}-{nth}"), str::to_owned)
}

fn collect(dir: &Path, out: &mut Vec<(PathBuf, String)>) {
    for entry in walkdir::WalkDir::new(dir).follow_links(true) {
        let Ok(entry) = entry else {
            continue;
        };
        if !entry.file_type().is_file() {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(dir) else {
            continue;
        };
        let Some(rel) = rel.to_str() else {
            continue;
        };
        out.push((entry.path().to_path_buf(), rel.to_owned()));
    }
}

fn icontheme_is_custom(theme: &Theme) -> bool {
    !theme.icon_theme.is_empty() && theme.icon_theme != DEFAULT_ICON_THEME
}

fn is_asset_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ASSET_ID
        && id.contains('.')
        && id.split('.').all(|segment| {
            !segment.is_empty()
                && segment
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
        })
}

fn is_bundle_id(id: &str) -> bool {
    id.split('.').count() >= 3 && crate::is_package_id(id)
}

fn icon_theme_dir(name: &str) -> Option<PathBuf> {
    data_dirs()
        .into_iter()
        .map(|dir| dir.join("icons").join(name))
        .find(|dir| dir.join("index.theme").is_file())
}

/// Where an Xcursor theme lives:
/// - `~/.icons`
/// - ot an XDG icons directory with a `cursors/` subdir.
fn cursor_theme_dir(name: &str) -> Option<PathBuf> {
    if name.is_empty() || Path::new(name).components().count() != 1 {
        return None;
    }
    std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join(".icons"))
        .into_iter()
        .chain(data_dirs().into_iter().map(|dir| dir.join("icons")))
        .map(|dir| dir.join(name))
        .find(|dir| dir.join("cursors").is_dir())
}

fn data_dirs() -> Vec<PathBuf> {
    let base = xdg::BaseDirectories::new();
    base.get_data_home()
        .into_iter()
        .chain(base.get_data_dirs())
        .collect()
}

fn source_version(dir: &Path, current: u64) -> Result<Option<u64>, Error> {
    let versions = versions_in(dir)?;
    if versions.iter().any(|(version, _)| *version == current) {
        return Ok(Some(current));
    }
    Ok(versions.into_iter().map(|(version, _)| version).max())
}

fn versions_in(dir: &Path) -> Result<Vec<(u64, PathBuf)>, Error> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(Error::Io(dir.to_path_buf(), err)),
    };
    Ok(entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .filter_map(|path| version_of(&path).map(|version| (version, path)))
        .collect())
}

/// Move wallpapers into place, merging with files already there.
fn install_wallpapers(from: &Path, to: &Path) -> Result<(), Error> {
    if !from.is_dir() {
        return Ok(());
    }
    if !to.exists() {
        return rename(from, to);
    }
    copy_tree(from, to)
}

fn copy_tree(from: &Path, to: &Path) -> Result<(), Error> {
    fs::create_dir_all(to).map_err(|err| Error::Io(to.to_path_buf(), err))?;
    let entries = fs::read_dir(from).map_err(|err| Error::Io(from.to_path_buf(), err))?;
    for entry in entries {
        let entry = entry.map_err(|err| Error::Io(from.to_path_buf(), err))?;
        let path = entry.path();
        let target = to.join(entry.file_name());
        if path.is_dir() {
            copy_tree(&path, &target)?;
        } else {
            fs::copy(&path, &target).map_err(|err| Error::Io(target, err))?;
        }
    }
    Ok(())
}

fn key_files(dir: &Path) -> Result<Vec<(String, Vec<u8>)>, Error> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(Error::Io(dir.to_path_buf(), err)),
    };
    let mut keys = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(key) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !path.is_file() {
            continue;
        }
        keys.push((key, fs::read(&path).map_err(|err| Error::Io(path, err))?));
    }
    keys.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(keys)
}
