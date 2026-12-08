//! Portable Typert artifact generation and loading.
//!
//! The JavaScript Typert loader imports generated `./typert` modules. Girder deliberately does
//! not execute package JavaScript, so its equivalent boundary is a JSON artifact. The artifact
//! contains the package face and the same type catalogue that the local emitters already expose.
//! Loading it is deterministic: parse JSON, build a contribution, and let
//! [`TypertRegistry::register`] apply all duplicate and endpoint checks atomically.

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    Catalogue, Method, Schema,
    registry::{
        Contribution, ContributionId, Face, PackageModel, TypertError, TypertRegistry, schema_key,
    },
};

/// The on-disk artifact emitted for one package face.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TypertArtifact {
    /// The package that owns the artifact.
    pub package: String,
    /// The side that produced it.
    pub face: Face,
    /// Types and Remote method signatures exported by the package.
    pub catalogue: Catalogue,
}

impl TypertArtifact {
    /// Builds an artifact from the generator's type catalogue.
    #[must_use]
    pub fn new(package: impl Into<String>, face: Face, catalogue: Catalogue) -> Self {
        Self {
            package: package.into(),
            face,
            catalogue,
        }
    }

    /// Renders the stable JSON representation.
    ///
    /// # Errors
    ///
    /// Returns a serialization error when the artifact cannot be represented as JSON.
    pub fn to_json(&self) -> Result<Value, serde_json::Error> {
        serde_json::to_value(self)
    }

    /// Parses one JSON artifact.
    ///
    /// # Errors
    ///
    /// Returns a JSON parsing error for malformed or incompatible data.
    pub fn from_json(value: Value) -> Result<Self, serde_json::Error> {
        serde_json::from_value(value)
    }

    /// Writes one artifact file.
    ///
    /// # Errors
    ///
    /// Returns an I/O or serialization error.
    pub fn write_to(&self, path: impl AsRef<Path>) -> Result<(), ArtifactError> {
        let text = serde_json::to_string_pretty(self)?;
        std::fs::write(path, format!("{text}\n"))?;
        Ok(())
    }

    /// Reads one artifact file.
    ///
    /// # Errors
    ///
    /// Returns an I/O or JSON parsing error.
    pub fn read_from(path: impl AsRef<Path>) -> Result<Self, ArtifactError> {
        let text = std::fs::read_to_string(path)?;
        Ok(serde_json::from_str(&text)?)
    }

    /// Converts the artifact into an atomic registry contribution.
    #[must_use]
    pub fn contribution(&self) -> Contribution {
        let mut contribution = Contribution::new(self.package.clone())
            .on_face(self.face)
            .with_model(PackageModel::default());

        for schema in self.catalogue.types.values() {
            let schema = schema.clone();
            contribution = contribution.with_schema(schema.name.clone(), move || schema);
        }
        for method in &self.catalogue.methods {
            contribution = contribution.with_invocation(invocation_of(&self.package, method));
        }
        contribution
    }

    /// Loads and registers this artifact into a registry.
    ///
    /// # Errors
    ///
    /// Returns an artifact parsing error or a registry validation error. Registry validation is
    /// atomic: a failed contribution leaves the registry unchanged.
    pub fn register_into(
        &self,
        registry: &mut TypertRegistry,
    ) -> Result<ContributionId, ArtifactError> {
        self.validate()?;
        Ok(registry.register(self.contribution())?)
    }

    fn validate(&self) -> Result<(), ArtifactError> {
        if self.package.trim().is_empty() {
            return Err(ArtifactError::Metadata(
                "typert artifact package must be non-empty".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Loads and registers one JSON artifact.
///
/// # Errors
///
/// Returns an I/O, JSON, or registry validation error.
pub fn load_into(
    path: impl AsRef<Path>,
    registry: &mut TypertRegistry,
) -> Result<ContributionId, ArtifactError> {
    TypertArtifact::read_from(path)?.register_into(registry)
}

/// Discovers and atomically loads every JSON artifact in a directory.
///
/// Files are sorted by path before registration, making startup deterministic. If one artifact
/// fails validation or conflicts with an earlier artifact, all contributions loaded by this call
/// are withdrawn again.
pub fn load_directory(
    directory: impl AsRef<Path>,
    registry: &mut TypertRegistry,
) -> Result<Vec<ContributionId>, ArtifactError> {
    let mut paths = std::fs::read_dir(directory.as_ref())?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<Vec<_>, _>>()?;
    paths.retain(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"));
    paths.sort();

    let artifacts = paths
        .iter()
        .map(TypertArtifact::read_from)
        .collect::<Result<Vec<_>, _>>()?;
    let mut registered = Vec::with_capacity(artifacts.len());
    for artifact in artifacts {
        match artifact.register_into(registry) {
            Ok(id) => registered.push(id),
            Err(error) => {
                for id in registered {
                    registry.withdraw(id);
                }
                return Err(error);
            }
        }
    }
    Ok(registered)
}

/// Errors raised while reading, decoding, or registering an artifact.
#[derive(Debug, thiserror::Error)]
pub enum ArtifactError {
    /// The artifact file could not be read or written.
    #[error("typert artifact I/O failed: {0}")]
    Io(#[from] std::io::Error),
    /// The artifact is not valid JSON for the artifact schema.
    #[error("typert artifact JSON is invalid: {0}")]
    Json(#[from] serde_json::Error),
    /// The artifact metadata is not usable by a loader.
    #[error("typert artifact metadata is invalid: {0}")]
    Metadata(String),
    /// The decoded artifact violates a registry invariant.
    #[error("typert artifact registration failed: {0}")]
    Registry(#[from] TypertError),
}

fn invocation_of(package: &str, method: &Method) -> super::registry::InvocationDescriptor {
    let mut descriptor = super::registry::InvocationDescriptor::new(
        format!("{package}#{}", method.qualified()),
        method.namespace.clone(),
        method.namespace.clone(),
        method.name.clone(),
    );
    for parameter in &method.parameters {
        let invocation_parameter =
            super::registry::InvocationParameter::json(parameter.name.clone());
        descriptor = if parameter.required {
            descriptor.with_parameter(invocation_parameter)
        } else {
            descriptor.with_parameter(invocation_parameter.accepting_undefined())
        };
    }
    descriptor = descriptor.returning(result_symbol(package, method));
    if let Some(docs) = &method.docs {
        descriptor = descriptor.with_description(docs.clone());
    }
    descriptor
}

fn result_symbol(package: &str, method: &Method) -> String {
    match &method.returns {
        Schema::Ref(name) => schema_key(package, name),
        _ => format!("{package}#{}:result", method.qualified()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Field, ObjectSchema, Parameter};

    fn catalogue() -> Catalogue {
        let mut catalogue = Catalogue::new(1);
        catalogue.define(ObjectSchema::new(
            "Goal",
            vec![Field::required("title", Schema::String)],
        ));
        catalogue.add(
            Method::new("goals", "create")
                .with_parameter(Parameter::required(
                    "request",
                    Schema::Ref("Goal".to_owned()),
                ))
                .returning(Schema::Ref("Goal".to_owned()))
                .with_docs("Creates a goal."),
        );
        catalogue
    }

    #[test]
    fn an_artifact_round_trips_and_registers_types_and_methods() {
        let artifact = TypertArtifact::new("@fixture/goals", Face::Host, catalogue());
        let json = artifact.to_json().expect("json");
        let decoded = TypertArtifact::from_json(json).expect("decode");
        assert_eq!(decoded, artifact);

        let mut registry = TypertRegistry::new();
        decoded.register_into(&mut registry).expect("register");
        assert_eq!(
            registry
                .get("@fixture/goals#Goal")
                .expect("schema")
                .schema
                .name,
            "Goal"
        );
        let invocation = registry.local("goals/create").expect("method");
        assert_eq!(invocation.parameters[0].wire, "request");
        assert_eq!(invocation.result, "@fixture/goals#Goal");
        assert_eq!(invocation.description.as_deref(), Some("Creates a goal."));
    }

    #[test]
    fn a_bad_artifact_is_rejected_without_partial_registration() {
        let mut json = TypertArtifact::new("@fixture/goals", Face::Host, catalogue())
            .to_json()
            .expect("json");
        json["catalogue"]["methods"][0]["name"] = Value::String("bad/name".to_owned());

        let artifact = TypertArtifact::from_json(json).expect("decode");
        let mut registry = TypertRegistry::new();
        let error = artifact.register_into(&mut registry).expect_err("invalid");
        assert!(matches!(
            error,
            ArtifactError::Registry(TypertError::Segment { .. })
        ));
        assert!(registry.get("@fixture/goals#Goal").is_none());
        assert!(registry.local_invocations().is_empty());
    }

    #[test]
    fn artifact_files_are_newline_terminated() {
        let path = std::env::temp_dir().join(format!(
            "girder-typert-artifact-{}-{}.json",
            std::process::id(),
            crate::now_millis()
        ));
        let artifact = TypertArtifact::new("@fixture/goals", Face::Host, catalogue());
        artifact.write_to(&path).expect("write");
        let text = std::fs::read_to_string(&path).expect("read");
        assert!(text.ends_with('\n'));
        assert_eq!(TypertArtifact::read_from(&path).expect("load"), artifact);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn method_parameters_added_as_optional_accept_undefined() {
        let mut catalogue = Catalogue::new(0);
        catalogue.add(
            Method::new("goals", "list")
                .with_parameter(Parameter::optional("after", Schema::String)),
        );
        let artifact = TypertArtifact::new("@fixture/goals", Face::Host, catalogue);
        let mut registry = TypertRegistry::new();
        artifact.register_into(&mut registry).expect("register");
        assert!(registry.local("goals/list").expect("method").parameters[0].accepts_undefined);
    }
}
