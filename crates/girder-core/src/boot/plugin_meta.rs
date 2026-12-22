//! Plugin display metadata from exported locale files, without executing plugin code.
//!
//! Upstream `readPluginMeta` resolves `<specifier>/locale/en.json` through Node and reads sibling
//! language files. Girder has no Cordis loader, so a package-root specifier is read from a
//! directory this process already knows, or from locale JSON shipped with the binary for the
//! built-in document packages.
//!
//! The Host returns the translation map. It does not pick a language.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

/// Maximum raw icon bytes admitted to plugin metadata.
const MAX_ICON_BYTES: u64 = 256 * 1024;

/// Built-in packages whose locale files ship with Girder.
struct BuiltinPackage {
    name: &'static str,
    description: &'static str,
    version: &'static str,
    locales: &'static [(&'static str, &'static str)],
}

const OFFICE_KIT: BuiltinPackage = BuiltinPackage {
    name: "@deepseek-ai/dsh-office-kit",
    description: "Shared Office rendering, conversion, and recalculation with bounded queues and caching",
    version: "0.2.3-alpha.2",
    locales: &[
        (
            "de",
            include_str!("../../assets/plugin-packages/office-kit/locale/de.json"),
        ),
        (
            "en",
            include_str!("../../assets/plugin-packages/office-kit/locale/en.json"),
        ),
        (
            "es",
            include_str!("../../assets/plugin-packages/office-kit/locale/es.json"),
        ),
        (
            "fr",
            include_str!("../../assets/plugin-packages/office-kit/locale/fr.json"),
        ),
        (
            "ja",
            include_str!("../../assets/plugin-packages/office-kit/locale/ja.json"),
        ),
        (
            "pt",
            include_str!("../../assets/plugin-packages/office-kit/locale/pt.json"),
        ),
        (
            "ru",
            include_str!("../../assets/plugin-packages/office-kit/locale/ru.json"),
        ),
        (
            "zh",
            include_str!("../../assets/plugin-packages/office-kit/locale/zh.json"),
        ),
    ],
};

const TOOL_OFFICE: BuiltinPackage = BuiltinPackage {
    name: "@deepseek-ai/dsh-tool-office",
    description: "Model-facing Office tools for rendering, converting, and recalculating documents",
    version: "0.2.3-alpha.2",
    locales: &[
        (
            "de",
            include_str!("../../assets/plugin-packages/tool-office/locale/de.json"),
        ),
        (
            "en",
            include_str!("../../assets/plugin-packages/tool-office/locale/en.json"),
        ),
        (
            "es",
            include_str!("../../assets/plugin-packages/tool-office/locale/es.json"),
        ),
        (
            "fr",
            include_str!("../../assets/plugin-packages/tool-office/locale/fr.json"),
        ),
        (
            "ja",
            include_str!("../../assets/plugin-packages/tool-office/locale/ja.json"),
        ),
        (
            "pt",
            include_str!("../../assets/plugin-packages/tool-office/locale/pt.json"),
        ),
        (
            "ru",
            include_str!("../../assets/plugin-packages/tool-office/locale/ru.json"),
        ),
        (
            "zh",
            include_str!("../../assets/plugin-packages/tool-office/locale/zh.json"),
        ),
    ],
};

const SKILL_OFFICE: BuiltinPackage = BuiltinPackage {
    name: "@deepseek-ai/dsh-skill-office",
    description: "Bundled Word, PowerPoint, and Excel workflows and Office operation guidance",
    version: "0.2.3-alpha.2",
    locales: &[
        (
            "de",
            include_str!("../../assets/plugin-packages/skill-office/locale/de.json"),
        ),
        (
            "en",
            include_str!("../../assets/plugin-packages/skill-office/locale/en.json"),
        ),
        (
            "es",
            include_str!("../../assets/plugin-packages/skill-office/locale/es.json"),
        ),
        (
            "fr",
            include_str!("../../assets/plugin-packages/skill-office/locale/fr.json"),
        ),
        (
            "ja",
            include_str!("../../assets/plugin-packages/skill-office/locale/ja.json"),
        ),
        (
            "pt",
            include_str!("../../assets/plugin-packages/skill-office/locale/pt.json"),
        ),
        (
            "ru",
            include_str!("../../assets/plugin-packages/skill-office/locale/ru.json"),
        ),
        (
            "zh",
            include_str!("../../assets/plugin-packages/skill-office/locale/zh.json"),
        ),
    ],
};

const WEB_APP: BuiltinPackage = BuiltinPackage {
    name: "@deepseek-ai/dsh-web-app",
    description: "The dsh browser-surface bundle: the web patch layer over dsh-base plus the runtime glue plugin (frontend dist serving, bash runtime variables, URL line)",
    version: "0.2.3-alpha.2",
    locales: &[
        (
            "de",
            include_str!("../../assets/plugin-packages/web-app/locale/de.json"),
        ),
        (
            "en",
            include_str!("../../assets/plugin-packages/web-app/locale/en.json"),
        ),
        (
            "es",
            include_str!("../../assets/plugin-packages/web-app/locale/es.json"),
        ),
        (
            "fr",
            include_str!("../../assets/plugin-packages/web-app/locale/fr.json"),
        ),
        (
            "ja",
            include_str!("../../assets/plugin-packages/web-app/locale/ja.json"),
        ),
        (
            "pt",
            include_str!("../../assets/plugin-packages/web-app/locale/pt.json"),
        ),
        (
            "ru",
            include_str!("../../assets/plugin-packages/web-app/locale/ru.json"),
        ),
        (
            "zh",
            include_str!("../../assets/plugin-packages/web-app/locale/zh.json"),
        ),
    ],
};

const BUILTIN_PACKAGES: &[&BuiltinPackage] = &[&OFFICE_KIT, &TOOL_OFFICE, &SKILL_OFFICE, &WEB_APP];

/// Document rows `girder serve` mounts for the official plugin page.
pub const DOCUMENT_ROWS: &[(&str, &str)] = &[
    ("office-kit", "@deepseek-ai/dsh-office-kit"),
    ("skill-office", "@deepseek-ai/dsh-skill-office"),
    ("tool-office", "@deepseek-ai/dsh-tool-office"),
];

/// The web profile bundle name the official plugin page iterates.
pub const WEB_APP_BUNDLE: &str = "@deepseek-ai/dsh-web-app";

/// Display metadata for a package-root specifier, or `None` when nothing is readable.
///
/// `directory` is an installed package root when the profile has one. Built-in document packages
/// answer from shipped locale JSON when that directory is absent. A missing package does not
/// fail the caller. Malformed files become `{ error }` so the plugin stays listed.
#[must_use]
pub fn plugin_meta(specifier: &str, directory: Option<&Path>) -> Option<Value> {
    let package_name = bare_package_name(specifier)?;
    if let Some(directory) = directory.filter(|path| path.is_dir()) {
        return match directory_meta(specifier, package_name, directory) {
            Ok(meta) => meta,
            Err(error) => Some(meta_error(specifier, &error)),
        };
    }
    builtin_package(package_name).map(|package| match builtin_meta(specifier, package) {
        Ok(Some(meta)) => meta,
        Ok(None) => json!({ "title": package.name }),
        Err(error) => meta_error(specifier, &error),
    })
}

/// Whether `name` is a built-in package this process can describe without an install.
#[must_use]
pub fn is_builtin_package(name: &str) -> bool {
    builtin_package(name).is_some()
}

/// Version of a built-in package, when this process ships one.
#[must_use]
pub fn builtin_version(name: &str) -> Option<&'static str> {
    builtin_package(name).map(|package| package.version)
}

/// Manifest description of a built-in package, when this process ships one.
#[must_use]
pub fn builtin_description(name: &str) -> Option<&'static str> {
    builtin_package(name).map(|package| package.description)
}

fn builtin_package(name: &str) -> Option<&'static BuiltinPackage> {
    BUILTIN_PACKAGES
        .iter()
        .copied()
        .find(|package| package.name == name)
}

fn meta_error(specifier: &str, error: &str) -> Value {
    json!({ "error": format!("Plugin metadata for {specifier}: {error}") })
}

fn builtin_meta(specifier: &str, package: &BuiltinPackage) -> Result<Option<Value>, String> {
    let mut dictionaries = BTreeMap::new();
    for (language, contents) in package.locales {
        let parsed: Value =
            serde_json::from_str(contents).map_err(|error| format!("{language}.json: {error}"))?;
        dictionaries.insert((*language).to_owned(), display_fields(&parsed, language)?);
    }
    Ok(assemble_meta(
        specifier,
        &dictionaries,
        Some(package.name),
        Some(package.description),
        None,
        None,
    ))
}

fn directory_meta(
    specifier: &str,
    package_name: &str,
    directory: &Path,
) -> Result<Option<Value>, String> {
    let package_root = specifier == package_name;
    let resource_root = resource_root(directory, specifier, package_name)?;
    let dictionaries = read_locale_dictionaries(&resource_root)?;
    let manifest = if package_root {
        read_manifest(directory)?
    } else {
        Manifest::default()
    };
    let mut icon = None;
    let mut icon_error = None;
    match read_icon(directory, &resource_root, package_root, &manifest) {
        Ok(value) => icon = value,
        Err(error) => icon_error = Some(error),
    }
    Ok(assemble_meta(
        specifier,
        &dictionaries,
        manifest.name.as_deref(),
        manifest.description.as_deref(),
        icon,
        icon_error,
    ))
}

fn resource_root(directory: &Path, specifier: &str, package_name: &str) -> Result<PathBuf, String> {
    if specifier == package_name {
        return Ok(directory.to_path_buf());
    }
    let subpath = specifier
        .strip_prefix(package_name)
        .and_then(|rest| rest.strip_prefix('/'))
        .unwrap_or("");
    if subpath.is_empty() {
        return Ok(directory.to_path_buf());
    }
    match contained_optional(directory, subpath)? {
        Some(path) if path.is_dir() => Ok(path),
        Some(_) => Err(format!(
            "{subpath}: plugin resource root must be a directory"
        )),
        None => Ok(directory.join(subpath)),
    }
}

fn assemble_meta(
    specifier: &str,
    dictionaries: &BTreeMap<String, DisplayFields>,
    title_fallback: Option<&str>,
    description_fallback: Option<&str>,
    icon: Option<String>,
    icon_error: Option<String>,
) -> Option<Value> {
    let title = localized_text(true, dictionaries, title_fallback, specifier);
    let description = localized_text(false, dictionaries, description_fallback, "");
    if title.is_none() && description.is_none() && icon.is_none() && icon_error.is_none() {
        return None;
    }
    let mut meta = Map::new();
    if let Some(title) = title {
        meta.insert("title".to_owned(), title);
    }
    if let Some(description) = description {
        meta.insert("description".to_owned(), description);
    }
    if let Some(icon) = icon {
        meta.insert("icon".to_owned(), Value::String(icon));
    }
    if let Some(error) = icon_error {
        meta.insert(
            "error".to_owned(),
            Value::String(format!("Plugin metadata for {specifier}: {error}")),
        );
    }
    Some(Value::Object(meta))
}

#[derive(Clone, Debug, Default)]
struct DisplayFields {
    title: Option<String>,
    description: Option<String>,
}

#[derive(Clone, Debug, Default)]
struct Manifest {
    name: Option<String>,
    description: Option<String>,
    icon: Option<String>,
    path: Option<PathBuf>,
}

fn display_fields(parsed: &Value, label: &str) -> Result<DisplayFields, String> {
    let object = parsed
        .as_object()
        .ok_or_else(|| format!("{label}: locale file must be an object"))?;
    let Some(meta) = object.get("meta") else {
        return Ok(DisplayFields::default());
    };
    let meta = meta
        .as_object()
        .ok_or_else(|| format!("{label}: meta must be an object"))?;
    Ok(DisplayFields {
        title: text_field(meta.get("title"), &format!("{label}: meta.title"))?,
        description: text_field(
            meta.get("description"),
            &format!("{label}: meta.description"),
        )?,
    })
}

fn text_field(value: Option<&Value>, path: &str) -> Result<Option<String>, String> {
    match value {
        None => Ok(None),
        Some(Value::String(text)) if !text.trim().is_empty() => Ok(Some(text.clone())),
        Some(_) => Err(format!("{path} must be a non-empty string")),
    }
}

fn localized_text(
    title: bool,
    dictionaries: &BTreeMap<String, DisplayFields>,
    fallback: Option<&str>,
    final_fallback: &str,
) -> Option<Value> {
    let mut translations = Map::new();
    for (language, fields) in dictionaries {
        let value = if title {
            fields.title.as_deref()
        } else {
            fields.description.as_deref()
        };
        if let Some(value) = value {
            translations.insert(language.clone(), Value::String(value.to_owned()));
        }
    }
    if translations.is_empty() {
        return fallback
            .filter(|text| !text.trim().is_empty())
            .map(|text| Value::String(text.to_owned()));
    }
    let english = translations
        .get("en")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            fallback
                .filter(|text| !text.trim().is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| final_fallback.to_owned());
    translations.insert("en".to_owned(), Value::String(english));
    Some(Value::Object(translations))
}

fn read_locale_dictionaries(
    package_root: &Path,
) -> Result<BTreeMap<String, DisplayFields>, String> {
    let locale_dir = package_root.join("locale");
    if !package_root.join("locale").join("en.json").is_file() {
        return Ok(BTreeMap::new());
    }
    let mut dictionaries = BTreeMap::new();
    let entries = std::fs::read_dir(&locale_dir).map_err(|error| format!("locale: {error}"))?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("locale: {error}"))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !std::path::Path::new(name)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        {
            continue;
        }
        let language = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
        if !is_locale_filename(language) {
            return Err(format!(
                "locale/{name} must use a language id as its filename"
            ));
        }
        let id = language.to_ascii_lowercase();
        if dictionaries.contains_key(&id) {
            return Err(format!("locale/{name} duplicates locale {id}"));
        }
        let path = contained_existing(package_root, &format!("locale/{name}"))?;
        let locale_real = locale_dir
            .canonicalize()
            .unwrap_or_else(|_| locale_dir.clone());
        if path.parent() != Some(locale_real.as_path()) {
            return Err(format!(
                "locale/{name} must share the English locale directory"
            ));
        }
        let contents =
            std::fs::read_to_string(&path).map_err(|error| format!("{name}: {error}"))?;
        let parsed: Value =
            serde_json::from_str(&contents).map_err(|error| format!("{name}: {error}"))?;
        dictionaries.insert(id, display_fields(&parsed, name)?);
    }
    if !dictionaries.contains_key("en") {
        return Err("locale/en.json is required when locale files are present".to_owned());
    }
    Ok(dictionaries)
}

fn read_manifest(directory: &Path) -> Result<Manifest, String> {
    let path = directory.join("package.json");
    if !path.is_file() {
        return Ok(Manifest::default());
    }
    let contained = contained_existing(directory, "package.json")?;
    let contents =
        std::fs::read_to_string(&contained).map_err(|error| format!("package.json: {error}"))?;
    let parsed: Value =
        serde_json::from_str(&contents).map_err(|error| format!("package.json: {error}"))?;
    let object = parsed
        .as_object()
        .ok_or_else(|| "package.json must be an object".to_owned())?;
    Ok(Manifest {
        name: fallback_text(object.get("name")),
        description: fallback_text(object.get("description")),
        icon: match object.get("icon") {
            None => None,
            Some(Value::String(icon)) => Some(icon.clone()),
            Some(_) => Some(String::new()),
        },
        path: Some(contained),
    })
}

fn fallback_text(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn read_icon(
    package_root: &Path,
    resource_root: &Path,
    package_root_specifier: bool,
    manifest: &Manifest,
) -> Result<Option<String>, String> {
    if package_root_specifier {
        if let Some(icon) = manifest.icon.as_deref() {
            if icon.trim().is_empty() {
                return Err("package.json: icon must be a non-empty string".to_owned());
            }
            if is_absolute_icon(icon) {
                return Err("package.json: icon must be a relative file path".to_owned());
            }
            let manifest_dir = manifest
                .path
                .as_deref()
                .and_then(Path::parent)
                .unwrap_or(package_root);
            return encode_icon(manifest_dir, package_root, icon, "package.json").map(Some);
        }
    }
    let search_root = if package_root_specifier {
        package_root
    } else {
        resource_root
    };
    for candidate in ["icon.svg", "icon.png", "icon.jpg", "icon.jpeg", "icon.webp"] {
        if search_root.join(candidate).is_file() {
            let relative = if search_root == package_root {
                candidate.to_owned()
            } else {
                let prefix = search_root
                    .strip_prefix(package_root)
                    .map(|path| path.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_default();
                if prefix.is_empty() {
                    candidate.to_owned()
                } else {
                    format!("{prefix}/{candidate}")
                }
            };
            return encode_icon(package_root, package_root, &relative, candidate).map(Some);
        }
    }
    Ok(None)
}

fn encode_icon(
    declare_root: &Path,
    package_root: &Path,
    relative: &str,
    label: &str,
) -> Result<String, String> {
    if is_absolute_icon(relative)
        || relative.contains('\\')
        || relative
            .split('/')
            .any(|segment| segment.is_empty() || segment == "." || segment == "..")
    {
        return Err(format!(
            "{label}: icon must remain inside its package directory"
        ));
    }
    let path = contained_existing(declare_root, relative)
        .map_err(|_| format!("{label}: icon must remain inside its package directory"))?;
    let package_real = package_root
        .canonicalize()
        .map_err(|error| format!("{label}: {error}"))?;
    if !path.starts_with(&package_real) {
        return Err(format!(
            "{label}: icon must remain inside its package directory"
        ));
    }
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let media_type = match extension.as_str() {
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        _ => return Err(format!("{label}: icon must be SVG, PNG, JPEG, or WebP")),
    };
    let metadata = std::fs::metadata(&path).map_err(|error| format!("{label}: {error}"))?;
    if !metadata.is_file() {
        return Err(format!("{label}: icon must be a regular file"));
    }
    if metadata.len() > MAX_ICON_BYTES {
        return Err(format!("{label}: icon exceeds 256 KiB"));
    }
    let bytes = std::fs::read(&path).map_err(|error| format!("{label}: {error}"))?;
    if bytes.len() as u64 > MAX_ICON_BYTES {
        return Err(format!("{label}: icon exceeds 256 KiB"));
    }
    Ok(format!(
        "data:{media_type};base64,{}",
        crate::attachment::encode_base64(&bytes)
    ))
}

fn contained_optional(root: &Path, relative: &str) -> Result<Option<PathBuf>, String> {
    if relative_is_unsafe(relative) {
        return Err(format!(
            "{relative}: path must remain inside its package directory"
        ));
    }
    let joined = root.join(relative);
    if !joined.exists() {
        return Ok(None);
    }
    Ok(Some(contained_existing(root, relative)?))
}

fn contained_existing(root: &Path, relative: &str) -> Result<PathBuf, String> {
    if relative_is_unsafe(relative) {
        return Err(format!(
            "{relative}: path must remain inside its package directory"
        ));
    }
    let root_real = root
        .canonicalize()
        .map_err(|error| format!("{}: {error}", root.display()))?;
    let file_real = root
        .join(relative)
        .canonicalize()
        .map_err(|error| format!("{relative}: {error}"))?;
    if !file_real.starts_with(&root_real) {
        return Err(format!(
            "{relative}: path must remain inside its package directory"
        ));
    }
    Ok(file_real)
}

fn relative_is_unsafe(relative: &str) -> bool {
    relative.contains('\\')
        || Path::new(relative).is_absolute()
        || relative
            .split('/')
            .any(|segment| segment.is_empty() || segment == "." || segment == "..")
}

fn is_absolute_icon(icon: &str) -> bool {
    Path::new(icon).is_absolute()
        || icon.starts_with('\\')
        || icon.as_bytes().get(1) == Some(&b':')
        || icon.contains("://")
}

fn is_locale_filename(language: &str) -> bool {
    let mut segments = language.split('-');
    let Some(first) = segments.next() else {
        return false;
    };
    if !(2..=8).contains(&first.len()) || !first.chars().all(|ch| ch.is_ascii_alphabetic()) {
        return false;
    }
    segments.all(|segment| {
        (1..=8).contains(&segment.len()) && segment.chars().all(|ch| ch.is_ascii_alphanumeric())
    })
}

/// Package name of a plugin specifier, or `None` for a file address or non-package name.
#[must_use]
pub fn bare_package_name(specifier: &str) -> Option<&str> {
    if specifier.is_empty()
        || specifier.starts_with('.')
        || specifier.starts_with('/')
        || specifier.starts_with('\\')
        || specifier.contains('\\')
        || specifier.contains("://")
        || specifier.starts_with("node:")
        || specifier.starts_with("cordis:")
    {
        return None;
    }
    if specifier.starts_with('@') {
        let mut parts = specifier.split('/');
        let scope = parts.next()?;
        let name = parts.next()?;
        if scope.len() < 2 || name.is_empty() {
            return None;
        }
        let end = scope.len() + 1 + name.len();
        return Some(&specifier[..end]);
    }
    let name = specifier.split('/').next()?;
    if name.is_empty() { None } else { Some(name) }
}

/// Rows declared by an installed bundle's patch, without executing the plugin.
#[must_use]
pub fn bundle_rows(directory: &Path, package_name: &str, entry_id: &str) -> Vec<(String, String)> {
    if directory.is_dir() {
        if let Some(rows) = read_patch_rows(directory) {
            if !rows.is_empty() {
                return rows;
            }
        }
    }
    vec![(entry_id.to_owned(), package_name.to_owned())]
}

fn read_patch_rows(directory: &Path) -> Option<Vec<(String, String)>> {
    let patch = ["cordis.patch.yml", "cordis.patch.yaml", "cordis.yml"]
        .into_iter()
        .map(|name| directory.join(name))
        .find(|path| path.is_file())?;
    let relative = patch.file_name()?.to_str()?;
    let contained = contained_existing(directory, relative).ok()?;
    let text = std::fs::read_to_string(contained).ok()?;
    let value: serde_norway::Value = serde_norway::from_str(&text).ok()?;
    let mut rows = Vec::new();
    collect_insert_rows(&value, &mut rows);
    Some(rows)
}

fn collect_insert_rows(value: &serde_norway::Value, rows: &mut Vec<(String, String)>) {
    match value {
        serde_norway::Value::Sequence(items) => {
            for item in items {
                collect_insert_rows(item, rows);
            }
        }
        serde_norway::Value::Mapping(map) => {
            if let Some(insert) = map.get(serde_norway::Value::String("insert".to_owned())) {
                collect_plugin_rows(insert, rows);
            }
        }
        _ => {}
    }
}

fn collect_plugin_rows(value: &serde_norway::Value, rows: &mut Vec<(String, String)>) {
    match value {
        serde_norway::Value::Sequence(items) => {
            for item in items {
                collect_plugin_rows(item, rows);
            }
        }
        serde_norway::Value::Mapping(map) => {
            let id = map
                .get(serde_norway::Value::String("id".to_owned()))
                .and_then(serde_norway::Value::as_str);
            let name = map
                .get(serde_norway::Value::String("name".to_owned()))
                .and_then(serde_norway::Value::as_str);
            if let (Some(id), Some(name)) = (id, name) {
                let grouped = map
                    .get(serde_norway::Value::String("group".to_owned()))
                    .and_then(serde_norway::Value::as_bool)
                    == Some(true);
                if !grouped {
                    rows.push((id.to_owned(), name.to_owned()));
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn title_zh_en(meta: &Value) -> (String, String) {
        let title = &meta["title"];
        (
            title["zh"].as_str().unwrap_or("").to_owned(),
            title["en"].as_str().unwrap_or("").to_owned(),
        )
    }

    #[test]
    fn builtin_document_packages_have_zh_and_en_titles() {
        let kit = plugin_meta("@deepseek-ai/dsh-office-kit", None).expect("office-kit");
        assert_eq!(
            title_zh_en(&kit),
            ("Office 套件".to_owned(), "Office kit".to_owned())
        );
        let skill = plugin_meta("@deepseek-ai/dsh-skill-office", None).expect("skill-office");
        assert_eq!(
            title_zh_en(&skill),
            ("Office 技能".to_owned(), "Office skills".to_owned())
        );
        let tool = plugin_meta("@deepseek-ai/dsh-tool-office", None).expect("tool-office");
        assert_eq!(
            title_zh_en(&tool),
            ("Office 工具".to_owned(), "Office tools".to_owned())
        );
    }

    #[test]
    fn missing_package_does_not_invent_metadata() {
        assert!(plugin_meta("no-such-girder-plugin", None).is_none());
        assert!(plugin_meta("./local.js", None).is_none());
    }

    #[test]
    fn malformed_locale_returns_an_error_object() {
        let dir = std::env::temp_dir().join(format!(
            "girder-plugin-meta-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("locale")).expect("locale");
        std::fs::write(
            dir.join("package.json"),
            r#"{"name":"broken-plugin","description":"Broken"}"#,
        )
        .expect("manifest");
        std::fs::write(dir.join("locale").join("en.json"), "{").expect("locale");
        let meta = plugin_meta("broken-plugin", Some(&dir)).expect("listed");
        assert!(
            meta["error"]
                .as_str()
                .unwrap_or("")
                .contains("Plugin metadata for broken-plugin"),
            "{meta}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn directory_locale_overrides_and_package_fields_fill_gaps() {
        let dir = std::env::temp_dir().join(format!(
            "girder-plugin-meta-dir-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("locale")).expect("locale");
        std::fs::write(
            dir.join("package.json"),
            r#"{"name":"localized","description":"Package introduction"}"#,
        )
        .expect("manifest");
        std::fs::write(
            dir.join("locale").join("en.json"),
            r#"{"meta":{"title":"English title"}}"#,
        )
        .expect("en");
        std::fs::write(
            dir.join("locale").join("zh.json"),
            r#"{"meta":{"title":"中文标题"}}"#,
        )
        .expect("zh");
        let meta = plugin_meta("localized", Some(&dir)).expect("meta");
        assert_eq!(meta["title"]["en"], "English title");
        assert_eq!(meta["title"]["zh"], "中文标题");
        assert_eq!(meta["description"], "Package introduction");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn icon_outside_the_package_is_refused_and_text_is_kept() {
        let dir = std::env::temp_dir().join(format!(
            "girder-plugin-meta-icon-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        std::fs::write(
            dir.join("package.json"),
            r#"{"name":"icon-plugin","description":"Has icon","icon":"../outside.svg"}"#,
        )
        .expect("manifest");
        let outside = dir.parent().unwrap().join("girder-outside-icon.svg");
        std::fs::write(&outside, "<svg/>").expect("outside");
        let meta = plugin_meta("icon-plugin", Some(&dir)).expect("meta");
        assert_eq!(meta["title"], "icon-plugin");
        assert!(meta.get("icon").is_none(), "{meta}");
        assert!(
            meta["error"]
                .as_str()
                .unwrap_or("")
                .contains("icon must remain inside"),
            "{meta}"
        );
        let _ = std::fs::remove_file(&outside);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
