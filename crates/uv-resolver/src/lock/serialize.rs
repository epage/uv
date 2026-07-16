use rustc_hash::FxHashMap;
use serde::Serializer;
use toml_edit::{Array, ArrayOfTables, DocumentMut, InlineTable, Item, Table, Value, value};

use uv_distribution_types::{RequiresPython, SimplifiedMarkerTree};
use uv_fs::PortablePath;
use uv_normalize::PackageName;
use uv_pep508::MarkerTree;
use uv_pypi_types::ConflictKind;

use crate::fork_strategy::ForkStrategy;
use crate::{ExcludeNewerOverride, ExcludeNewerValue, PrereleaseMode, ResolutionMode};

use super::{
    Dependency, DirectSource, Lock, Package, PackageId, RegistrySource, ResolverManifest,
    ResolverOptions, Source, SourceDist, Wheel, WheelWireSource, each_element_on_its_line_array,
    simplified_universal_markers,
};

pub(super) fn to_toml(lock: &Lock) -> Result<String, toml_edit::ser::Error> {
    write_lock(lock)
}

fn write_lock(lock: &Lock) -> Result<String, toml_edit::ser::Error> {
    // Catch a lockfile where the union of fork markers doesn't cover the supported
    // environments.
    debug_assert!(lock.check_marker_coverage().is_ok());

    // We construct a TOML document manually instead of going through Serde to enable
    // the use of inline tables.
    let mut doc = toml_edit::DocumentMut::new();
    doc.insert("version", value(i64::from(lock.version)));

    if lock.revision > 0 {
        doc.insert("revision", value(i64::from(lock.revision)));
    }

    doc.insert("requires-python", value(lock.requires_python.to_string()));

    if !lock.fork_markers.is_empty() {
        let fork_markers = each_element_on_its_line_array(
            simplified_universal_markers(&lock.fork_markers, &lock.requires_python).into_iter(),
        );
        if !fork_markers.is_empty() {
            doc.insert("resolution-markers", value(fork_markers));
        }
    }

    // The simplified marker space covered by this resolution.
    let simplified_environment =
        SimplifiedMarkerTree::new(&lock.requires_python, lock.fork_markers_union())
            .as_simplified_marker_tree();

    if !lock.supported_environments.is_empty() {
        let supported_environments = each_element_on_its_line_array(
            lock.supported_environments
                .iter()
                .copied()
                .map(|marker| SimplifiedMarkerTree::new(&lock.requires_python, marker))
                .filter_map(SimplifiedMarkerTree::try_to_string),
        );
        doc.insert("supported-markers", value(supported_environments));
    }

    if !lock.required_environments.is_empty() {
        let required_environments = each_element_on_its_line_array(
            lock.required_environments
                .iter()
                .copied()
                .map(|marker| SimplifiedMarkerTree::new(&lock.requires_python, marker))
                .filter_map(SimplifiedMarkerTree::try_to_string),
        );
        doc.insert("required-markers", value(required_environments));
    }

    if !lock.conflicts.is_empty() {
        let mut list = Array::new();
        for set in lock.conflicts.iter() {
            list.push(each_element_on_its_line_array(set.iter().map(|item| {
                let mut table = InlineTable::new();
                table.insert("package", Value::from(item.package().to_string()));
                match item.kind() {
                    ConflictKind::Project => {}
                    ConflictKind::Extra(extra) => {
                        table.insert("extra", Value::from(extra.to_string()));
                    }
                    ConflictKind::Group(group) => {
                        table.insert("group", Value::from(group.to_string()));
                    }
                }
                table
            })));
        }
        doc.insert("conflicts", value(list));
    }

    write_options(&mut doc, &lock.options);
    write_manifest(&mut doc, &lock.manifest)?;

    // Count the number of packages for each package name. When
    // there's only one package for a particular package name (the
    // overwhelmingly common case), we can omit some data (like source and
    // version) on dependency edges since it is strictly redundant.
    let mut dist_count_by_name: FxHashMap<PackageName, u64> = FxHashMap::default();
    for dist in &lock.packages {
        *dist_count_by_name.entry(dist.id.name.clone()).or_default() += 1;
    }

    let mut packages = ArrayOfTables::new();
    for dist in &lock.packages {
        packages.push(write_package(
            dist,
            &lock.requires_python,
            simplified_environment,
            &dist_count_by_name,
        )?);
    }

    doc.insert("package", Item::ArrayOfTables(packages));
    Ok(doc.to_string())
}

fn write_options(doc: &mut DocumentMut, options: &ResolverOptions) {
    // Write the settings that were used to generate the resolution.
    // This enables us to invalidate the lockfile if the user changes
    // their settings.
    {
        let mut options_table = Table::new();

        if options.resolution_mode != ResolutionMode::default() {
            options_table.insert(
                "resolution-mode",
                value(options.resolution_mode.to_string()),
            );
        }
        if options.prerelease_mode != PrereleaseMode::default() {
            options_table.insert(
                "prerelease-mode",
                value(options.prerelease_mode.to_string()),
            );
        }
        if options.fork_strategy != ForkStrategy::default() {
            options_table.insert("fork-strategy", value(options.fork_strategy.to_string()));
        }
        let exclude_newer = &options.exclude_newer;
        if !exclude_newer.is_empty() {
            // Always serialize global exclude-newer as a string
            if let Some(global) = &exclude_newer.global {
                if let Some(span) = global.span() {
                    // When a relative span is present, write a no-op timestamp to avoid
                    // merge conflicts in the lockfile. In a future version of uv, we'll drop
                    // this field entirely but it's retained for backwards compatibility for now.
                    let mut noop = value(ExcludeNewerValue::PLACEHOLDER);
                    if let Item::Value(ref mut v) = noop {
                        v.decor_mut().set_suffix(" # This has no effect and is included for backwards compatibility when using relative exclude-newer values.");
                    }
                    options_table.insert("exclude-newer", noop);
                    options_table.insert("exclude-newer-span", value(span.to_string()));
                } else {
                    options_table.insert("exclude-newer", value(global.to_string()));
                }
            }

            // Serialize package-specific exclusions as a separate field
            if !exclude_newer.package.is_empty() {
                let mut package_table = toml_edit::Table::new();
                for (name, setting) in &exclude_newer.package {
                    match setting {
                        ExcludeNewerOverride::Enabled(exclude_newer_value) => {
                            if let Some(span) = exclude_newer_value.span() {
                                // When a relative span is present, write a no-op timestamp
                                // for backwards compatibility. This matches treatment for
                                // the global `exclude-newer`.
                                let mut inline = toml_edit::InlineTable::new();
                                inline.insert("timestamp", ExcludeNewerValue::PLACEHOLDER.into());
                                inline.insert("span", span.to_string().into());
                                package_table.insert(name.as_ref(), Item::Value(inline.into()));
                            } else {
                                // Serialize as simple string
                                package_table
                                    .insert(name.as_ref(), value(exclude_newer_value.to_string()));
                            }
                        }
                        ExcludeNewerOverride::Disabled => {
                            package_table.insert(name.as_ref(), value(false));
                        }
                    }
                }
                options_table.insert("exclude-newer-package", Item::Table(package_table));
            }
        }

        if !options_table.is_empty() {
            doc.insert("options", Item::Table(options_table));
        }
    }
}

fn write_manifest(
    doc: &mut DocumentMut,
    manifest: &ResolverManifest,
) -> Result<(), toml_edit::ser::Error> {
    // Write the manifest that was used to generate the resolution.
    {
        let mut manifest_table = Table::new();

        if !manifest.members.is_empty() {
            manifest_table.insert(
                "members",
                value(each_element_on_its_line_array(
                    manifest
                        .members
                        .iter()
                        .map(std::string::ToString::to_string),
                )),
            );
        }

        if !manifest.requirements.is_empty() {
            let requirements = manifest
                .requirements
                .iter()
                .map(|requirement| {
                    serde::Serialize::serialize(
                        &requirement,
                        toml_edit::ser::ValueSerializer::new(),
                    )
                })
                .collect::<Result<Vec<_>, _>>()?;
            let requirements = match requirements.as_slice() {
                [] => Array::new(),
                [requirement] => Array::from_iter([requirement]),
                requirements => each_element_on_its_line_array(requirements.iter()),
            };
            manifest_table.insert("requirements", value(requirements));
        }

        if !manifest.constraints.is_empty() {
            let constraints = manifest
                .constraints
                .iter()
                .map(|requirement| {
                    serde::Serialize::serialize(
                        &requirement,
                        toml_edit::ser::ValueSerializer::new(),
                    )
                })
                .collect::<Result<Vec<_>, _>>()?;
            let constraints = match constraints.as_slice() {
                [] => Array::new(),
                [requirement] => Array::from_iter([requirement]),
                constraints => each_element_on_its_line_array(constraints.iter()),
            };
            manifest_table.insert("constraints", value(constraints));
        }

        if !manifest.overrides.is_empty() {
            let overrides = manifest
                .overrides
                .iter()
                .map(|requirement| {
                    serde::Serialize::serialize(
                        &requirement,
                        toml_edit::ser::ValueSerializer::new(),
                    )
                })
                .collect::<Result<Vec<_>, _>>()?;
            let overrides = match overrides.as_slice() {
                [] => Array::new(),
                [requirement] => Array::from_iter([requirement]),
                overrides => each_element_on_its_line_array(overrides.iter()),
            };
            manifest_table.insert("overrides", value(overrides));
        }

        if !manifest.excludes.is_empty() {
            let excludes = manifest
                .excludes
                .iter()
                .map(|name| {
                    serde::Serialize::serialize(&name, toml_edit::ser::ValueSerializer::new())
                })
                .collect::<Result<Vec<_>, _>>()?;
            let excludes = match excludes.as_slice() {
                [] => Array::new(),
                [name] => Array::from_iter([name]),
                excludes => each_element_on_its_line_array(excludes.iter()),
            };
            manifest_table.insert("excludes", value(excludes));
        }

        if !manifest.build_constraints.is_empty() {
            let build_constraints = manifest
                .build_constraints
                .iter()
                .map(|requirement| {
                    serde::Serialize::serialize(
                        &requirement,
                        toml_edit::ser::ValueSerializer::new(),
                    )
                })
                .collect::<Result<Vec<_>, _>>()?;
            let build_constraints = match build_constraints.as_slice() {
                [] => Array::new(),
                [requirement] => Array::from_iter([requirement]),
                build_constraints => each_element_on_its_line_array(build_constraints.iter()),
            };
            manifest_table.insert("build-constraints", value(build_constraints));
        }

        if !manifest.dependency_groups.is_empty() {
            let mut dependency_groups = Table::new();
            for (extra, requirements) in &manifest.dependency_groups {
                let requirements = requirements
                    .iter()
                    .map(|requirement| {
                        serde::Serialize::serialize(
                            &requirement,
                            toml_edit::ser::ValueSerializer::new(),
                        )
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let requirements = match requirements.as_slice() {
                    [] => Array::new(),
                    [requirement] => Array::from_iter([requirement]),
                    requirements => each_element_on_its_line_array(requirements.iter()),
                };
                if !requirements.is_empty() {
                    dependency_groups.insert(extra.as_ref(), value(requirements));
                }
            }
            if !dependency_groups.is_empty() {
                manifest_table.insert("dependency-groups", Item::Table(dependency_groups));
            }
        }

        if !manifest.dependency_metadata.is_empty() {
            let mut tables = ArrayOfTables::new();
            for metadata in &manifest.dependency_metadata {
                let mut table = Table::new();
                table.insert("name", value(metadata.name.to_string()));
                if let Some(version) = metadata.version.as_ref() {
                    table.insert("version", value(version.to_string()));
                }
                if !metadata.requires_dist.is_empty() {
                    table.insert(
                        "requires-dist",
                        value(serde::Serialize::serialize(
                            &metadata.requires_dist,
                            toml_edit::ser::ValueSerializer::new(),
                        )?),
                    );
                }
                if let Some(requires_python) = metadata.requires_python.as_ref() {
                    table.insert("requires-python", value(requires_python.to_string()));
                }
                if !metadata.provides_extra.is_empty() {
                    table.insert(
                        "provides-extras",
                        value(serde::Serialize::serialize(
                            &metadata.provides_extra,
                            toml_edit::ser::ValueSerializer::new(),
                        )?),
                    );
                }
                tables.push(table);
            }
            manifest_table.insert("dependency-metadata", Item::ArrayOfTables(tables));
        }

        if !manifest_table.is_empty() {
            doc.insert("manifest", Item::Table(manifest_table));
        }
    }

    Ok(())
}

fn write_package(
    package: &Package,
    requires_python: &RequiresPython,
    simplified_environment: MarkerTree,
    dist_count_by_name: &FxHashMap<PackageName, u64>,
) -> Result<Table, toml_edit::ser::Error> {
    let mut table = Table::new();

    write_package_id(&package.id, None, &mut table);

    if !package.fork_markers.is_empty() {
        let fork_markers = each_element_on_its_line_array(
            simplified_universal_markers(&package.fork_markers, requires_python).into_iter(),
        );
        if !fork_markers.is_empty() {
            table.insert("resolution-markers", value(fork_markers));
        }
    }

    if !package.dependencies.is_empty() {
        let deps = each_element_on_its_line_array(package.dependencies.iter().map(|dep| {
            write_dependency(dep, simplified_environment, dist_count_by_name).into_inline_table()
        }));
        table.insert("dependencies", value(deps));
    }

    if !package.optional_dependencies.is_empty() {
        let mut optional_deps = Table::new();
        for (extra, deps) in &package.optional_dependencies {
            let deps = each_element_on_its_line_array(deps.iter().map(|dep| {
                write_dependency(dep, simplified_environment, dist_count_by_name)
                    .into_inline_table()
            }));
            if !deps.is_empty() {
                optional_deps.insert(extra.as_ref(), value(deps));
            }
        }
        if !optional_deps.is_empty() {
            table.insert("optional-dependencies", Item::Table(optional_deps));
        }
    }

    if !package.dependency_groups.is_empty() {
        let mut dependency_groups = Table::new();
        for (extra, deps) in &package.dependency_groups {
            let deps = each_element_on_its_line_array(deps.iter().map(|dep| {
                write_dependency(dep, simplified_environment, dist_count_by_name)
                    .into_inline_table()
            }));
            if !deps.is_empty() {
                dependency_groups.insert(extra.as_ref(), value(deps));
            }
        }
        if !dependency_groups.is_empty() {
            table.insert("dev-dependencies", Item::Table(dependency_groups));
        }
    }

    if let Some(ref sdist) = package.sdist {
        table.insert("sdist", value(write_source_dist(sdist)?));
    }

    if !package.wheels.is_empty() {
        let wheels = each_element_on_its_line_array(
            package
                .wheels
                .iter()
                .map(write_wheel)
                .collect::<Result<Vec<_>, _>>()?
                .into_iter(),
        );
        table.insert("wheels", value(wheels));
    }

    // Write the package metadata, if non-empty.
    {
        let mut metadata_table = Table::new();

        if !package.metadata.requires_dist.is_empty() {
            let requires_dist = package
                .metadata
                .requires_dist
                .iter()
                .map(|requirement| {
                    serde::Serialize::serialize(
                        &requirement,
                        toml_edit::ser::ValueSerializer::new(),
                    )
                })
                .collect::<Result<Vec<_>, _>>()?;
            let requires_dist = match requires_dist.as_slice() {
                [] => Array::new(),
                [requirement] => Array::from_iter([requirement]),
                requires_dist => each_element_on_its_line_array(requires_dist.iter()),
            };
            metadata_table.insert("requires-dist", value(requires_dist));
        }

        if !package.metadata.dependency_groups.is_empty() {
            let mut dependency_groups = Table::new();
            for (extra, deps) in &package.metadata.dependency_groups {
                let deps = deps
                    .iter()
                    .map(|requirement| {
                        serde::Serialize::serialize(
                            &requirement,
                            toml_edit::ser::ValueSerializer::new(),
                        )
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let deps = match deps.as_slice() {
                    [] => Array::new(),
                    [requirement] => Array::from_iter([requirement]),
                    deps => each_element_on_its_line_array(deps.iter()),
                };
                dependency_groups.insert(extra.as_ref(), value(deps));
            }
            if !dependency_groups.is_empty() {
                metadata_table.insert("requires-dev", Item::Table(dependency_groups));
            }
        }

        if !package.metadata.provides_extra.is_empty() {
            let provides_extras = package
                .metadata
                .provides_extra
                .iter()
                .map(|extra| {
                    serde::Serialize::serialize(&extra, toml_edit::ser::ValueSerializer::new())
                })
                .collect::<Result<Vec<_>, _>>()?;
            // This is just a list of names, so linebreaking it is excessive.
            let provides_extras = Array::from_iter(provides_extras);
            metadata_table.insert("provides-extras", value(provides_extras));
        }

        if !metadata_table.is_empty() {
            table.insert("metadata", Item::Table(metadata_table));
        }
    }

    Ok(table)
}

/// Writes this package ID inline into the table given.
///
/// When a map is given, and if the package name in this ID is unambiguous
/// (i.e., it has a count of 1 in the map), then the `version` and `source`
/// fields are omitted. In all other cases, including when a map is not
/// given, the `version` and `source` fields are written.
fn write_package_id(
    package_id: &PackageId,
    dist_count_by_name: Option<&FxHashMap<PackageName, u64>>,
    table: &mut Table,
) {
    let count = dist_count_by_name.and_then(|map| map.get(&package_id.name).copied());
    table.insert("name", value(package_id.name.to_string()));
    if count.is_none_or(|count| count > 1) {
        if let Some(version) = &package_id.version {
            table.insert("version", value(version.to_string()));
        }
        write_source(&package_id.source, table);
    }
}

fn write_source(source: &Source, table: &mut Table) {
    let mut source_table = InlineTable::new();
    match source {
        Source::Registry(source) => match source {
            RegistrySource::Url(url) => {
                source_table.insert("registry", Value::from(url.as_ref()));
            }
            RegistrySource::Path(path) => {
                source_table.insert(
                    "registry",
                    Value::from(PortablePath::from(path).to_string()),
                );
            }
        },
        Source::Git(url, _) => {
            source_table.insert("git", Value::from(url.as_ref()));
        }
        Source::Direct(url, DirectSource { subdirectory }) => {
            source_table.insert("url", Value::from(url.as_ref()));
            if let Some(ref subdirectory) = *subdirectory {
                source_table.insert(
                    "subdirectory",
                    Value::from(PortablePath::from(subdirectory).to_string()),
                );
            }
        }
        Source::Path(path) => {
            source_table.insert("path", Value::from(PortablePath::from(path).to_string()));
        }
        Source::Directory(path) => {
            source_table.insert(
                "directory",
                Value::from(PortablePath::from(path).to_string()),
            );
        }
        Source::Editable(path) => {
            source_table.insert(
                "editable",
                Value::from(PortablePath::from(path).to_string()),
            );
        }
        Source::Virtual(path) => {
            source_table.insert("virtual", Value::from(PortablePath::from(path).to_string()));
        }
    }
    table.insert("source", value(source_table));
}

/// Returns the TOML representation of this source distribution.
fn write_source_dist(source_dist: &SourceDist) -> Result<InlineTable, toml_edit::ser::Error> {
    let mut table = InlineTable::new();
    match source_dist {
        SourceDist::Metadata { .. } => {}
        SourceDist::Url { url, .. } => {
            table.insert("url", Value::from(url.as_ref()));
        }
        SourceDist::Path { path, .. } => {
            table.insert("path", Value::from(PortablePath::from(path).to_string()));
        }
    }
    if let Some(hash) = source_dist.hash() {
        table.insert("hash", Value::from(hash.to_string()));
    }
    if let Some(size) = source_dist.size() {
        table.insert(
            "size",
            toml_edit::ser::ValueSerializer::new().serialize_u64(size)?,
        );
    }
    if let Some(upload_time) = source_dist.upload_time() {
        table.insert("upload-time", Value::from(upload_time.to_string()));
    }
    Ok(table)
}

/// Returns the TOML representation of this wheel.
fn write_wheel(wheel: &Wheel) -> Result<InlineTable, toml_edit::ser::Error> {
    let mut table = InlineTable::new();
    match &wheel.url {
        WheelWireSource::Url { url } => {
            table.insert("url", Value::from(url.as_ref()));
        }
        WheelWireSource::Path { path } => {
            table.insert("path", Value::from(PortablePath::from(path).to_string()));
        }
        WheelWireSource::Filename { filename } => {
            table.insert("filename", Value::from(filename.to_string()));
        }
    }
    if let Some(ref hash) = wheel.hash {
        table.insert("hash", Value::from(hash.to_string()));
    }
    if let Some(size) = wheel.size {
        table.insert(
            "size",
            toml_edit::ser::ValueSerializer::new().serialize_u64(size)?,
        );
    }
    if let Some(upload_time) = wheel.upload_time {
        table.insert("upload-time", Value::from(upload_time.to_string()));
    }
    if let Some(zstd) = &wheel.zstd {
        let mut inner = InlineTable::new();
        if let Some(ref hash) = zstd.hash {
            inner.insert("hash", Value::from(hash.to_string()));
        }
        if let Some(size) = zstd.size {
            inner.insert(
                "size",
                toml_edit::ser::ValueSerializer::new().serialize_u64(size)?,
            );
        }
        table.insert("zstd", Value::from(inner));
    }
    Ok(table)
}

/// Returns the TOML representation of this dependency.
fn write_dependency(
    dependency: &Dependency,
    simplified_environment: MarkerTree,
    dist_count_by_name: &FxHashMap<PackageName, u64>,
) -> Table {
    let mut table = Table::new();
    write_package_id(&dependency.package_id, Some(dist_count_by_name), &mut table);
    if !dependency.extra.is_empty() {
        let extra_array = dependency
            .extra
            .iter()
            .map(ToString::to_string)
            .collect::<Array>();
        table.insert("extra", value(extra_array));
    }
    // Avoid restating the resolution's environment on every dependency edge.
    if let Some(marker) = dependency
        .simplified_marker
        .as_simplified_marker_tree()
        .restrict(simplified_environment)
        .try_to_string()
    {
        table.insert("marker", value(marker));
    }

    table
}
