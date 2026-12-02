use std::{path::PathBuf, sync::Arc};

use ctx_history_core::CertifiedSource;

use super::super::{
    authenticate_frozen_prefix, authenticate_frozen_prefix_sha256,
    observe_opened_file_allow_append, observe_opened_file_leaf, revalidate_frozen_prefix,
    revalidate_frozen_prefix_sha256, JsonlFileObservation, JsonlMutableFirstRecord,
};
use super::super::{
    JsonlFamilyError, JsonlFamilyRuntime, JsonlResult, OpenedProviderSourceFile, ProviderSourceRoot,
};
use super::{
    FamilyCheckpoint, JsonlFamilyAdapter, JsonlFamilyAppendTrustContract, JsonlFamilyLeaf,
};

mod binding;
#[doc(hidden)]
pub use binding::JsonlFamilyTerminalLeafBinding;

/// Task-local physical evidence for one optimized or generic JSONL leaf.
///
/// This is deliberately not serialized into a source frontier. It retains the
/// admitted route authority only until the generation's terminal callback and
/// lets the shared family enforce append-safe versus exact replacement rules.
const TERMINAL_CERTIFICATE_BINDING_DOMAIN: &[u8] =
    b"ctx.task-local-jsonl-terminal-certificate-v1\0";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonlFamilyTerminalPrefixHash {
    Sha256,
    SharedJsonlDomain,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum JsonlFamilyTerminalPhysicalBinding {
    AppendOnlySameObjectV1 {
        certified_prefix_end: u64,
        admitted_eof_sha256: Option<[u8; 32]>,
    },
    FrozenPrefix {
        prefix_length: u64,
        prefix_sha256: [u8; 32],
        hash_kind: JsonlFamilyTerminalPrefixHash,
        force_authentication: bool,
        mutable_first_record: Option<JsonlMutableFirstRecord>,
    },
    ExactFile,
}

#[derive(Debug)]
pub enum JsonlFamilyTerminalProof<E: JsonlFamilyError> {
    AppendOnlySameObjectV1 {
        binding: Option<JsonlFamilyTerminalLeafBinding>,
        source_path: PathBuf,
        authority_path: PathBuf,
        authority: Arc<ProviderSourceRoot<E>>,
        admitted: JsonlFileObservation,
        certified_prefix_end: u64,
        admitted_eof_sha256: Option<[u8; 32]>,
    },
    FrozenPrefix {
        binding: Option<JsonlFamilyTerminalLeafBinding>,
        source_path: PathBuf,
        authority_path: PathBuf,
        authority: Arc<ProviderSourceRoot<E>>,
        admitted: JsonlFileObservation,
        prefix_length: u64,
        prefix_sha256: [u8; 32],
        hash_kind: JsonlFamilyTerminalPrefixHash,
        force_authentication: bool,
        mutable_first_record: Option<JsonlMutableFirstRecord>,
    },
    ExactFile {
        binding: Option<JsonlFamilyTerminalLeafBinding>,
        source_path: PathBuf,
        authority_path: PathBuf,
        authority: Arc<ProviderSourceRoot<E>>,
        observation: JsonlFileObservation,
    },
}

impl<E: JsonlFamilyError> Clone for JsonlFamilyTerminalProof<E> {
    fn clone(&self) -> Self {
        match self {
            Self::AppendOnlySameObjectV1 {
                binding,
                source_path,
                authority_path,
                authority,
                admitted,
                certified_prefix_end,
                admitted_eof_sha256,
            } => Self::AppendOnlySameObjectV1 {
                binding: binding.clone(),
                source_path: source_path.clone(),
                authority_path: authority_path.clone(),
                authority: Arc::clone(authority),
                admitted: admitted.clone(),
                certified_prefix_end: *certified_prefix_end,
                admitted_eof_sha256: *admitted_eof_sha256,
            },
            Self::FrozenPrefix {
                binding,
                source_path,
                authority_path,
                authority,
                admitted,
                prefix_length,
                prefix_sha256,
                hash_kind,
                force_authentication,
                mutable_first_record,
            } => Self::FrozenPrefix {
                binding: binding.clone(),
                source_path: source_path.clone(),
                authority_path: authority_path.clone(),
                authority: Arc::clone(authority),
                admitted: admitted.clone(),
                prefix_length: *prefix_length,
                prefix_sha256: *prefix_sha256,
                hash_kind: *hash_kind,
                force_authentication: *force_authentication,
                mutable_first_record: *mutable_first_record,
            },
            Self::ExactFile {
                binding,
                source_path,
                authority_path,
                authority,
                observation,
            } => Self::ExactFile {
                binding: binding.clone(),
                source_path: source_path.clone(),
                authority_path: authority_path.clone(),
                authority: Arc::clone(authority),
                observation: observation.clone(),
            },
        }
    }
}

impl<E: JsonlFamilyError> JsonlFamilyTerminalProof<E> {
    /// Certifies a parsed prefix using the provider's explicit immutable-prefix
    /// contract. Same-object growth is accepted without hashing retained bytes;
    /// bytes beyond `certified_prefix_end` remain dirty for a successor refresh.
    pub(super) fn append_only_same_object_v1<R: JsonlFamilyRuntime<Error = E>>(
        adapter: &dyn JsonlFamilyAdapter<Runtime = R>,
        leaf: &JsonlFamilyLeaf<E>,
        certificate: &CertifiedSource,
        certified_prefix_end: u64,
        admitted_eof_sha256: Option<[u8; 32]>,
    ) -> JsonlResult<Self, E> {
        let proof = Self::bind_admitted_append_only_same_object_v1(
            adapter,
            leaf,
            certificate,
            certified_prefix_end,
            admitted_eof_sha256,
        )?;
        let opened = leaf.authority.open_file(&leaf.authority_path)?;
        let current = observe_opened_file_allow_append(&leaf.source_path, &opened)?;
        if !leaf.observation.admits_frozen_prefix_in(&current) {
            return Err(E::source_changed());
        }
        if current != leaf.observation && current.length() == leaf.observation.length() {
            Self::authenticate_append_only_dirty_hint(&proof, &opened)?;
        }
        Ok(proof)
    }

    fn bind_admitted_append_only_same_object_v1<R: JsonlFamilyRuntime<Error = E>>(
        adapter: &dyn JsonlFamilyAdapter<Runtime = R>,
        leaf: &JsonlFamilyLeaf<E>,
        certificate: &CertifiedSource,
        certified_prefix_end: u64,
        admitted_eof_sha256: Option<[u8; 32]>,
    ) -> JsonlResult<Self, E> {
        if certified_prefix_end > leaf.observation.length()
            || certified_prefix_end != certificate.counts().certified_bytes
        {
            return Err(E::source_changed());
        }
        let physical = JsonlFamilyTerminalPhysicalBinding::AppendOnlySameObjectV1 {
            certified_prefix_end,
            admitted_eof_sha256,
        };
        let binding = JsonlFamilyTerminalLeafBinding::new(adapter, leaf, certificate, physical)?;
        Ok(Self::AppendOnlySameObjectV1 {
            binding: Some(binding),
            source_path: leaf.source_path.clone(),
            authority_path: leaf.authority_path.clone(),
            authority: Arc::clone(&leaf.authority),
            admitted: leaf.observation.clone(),
            certified_prefix_end,
            admitted_eof_sha256,
        })
    }

    pub fn frozen_prefix<R: JsonlFamilyRuntime<Error = E>>(
        adapter: &dyn JsonlFamilyAdapter<Runtime = R>,
        leaf: &JsonlFamilyLeaf<E>,
        certificate: &CertifiedSource,
        prefix_length: u64,
        prefix_sha256: [u8; 32],
    ) -> JsonlResult<Self, E> {
        Self::frozen_prefix_with_hash(
            adapter,
            leaf,
            certificate,
            prefix_length,
            prefix_sha256,
            JsonlFamilyTerminalPrefixHash::Sha256,
            false,
        )
    }

    pub(super) fn frozen_shared_prefix<R: JsonlFamilyRuntime<Error = E>>(
        adapter: &dyn JsonlFamilyAdapter<Runtime = R>,
        leaf: &JsonlFamilyLeaf<E>,
        certificate: &CertifiedSource,
        prefix_length: u64,
        prefix_sha256: [u8; 32],
    ) -> JsonlResult<Self, E> {
        Self::frozen_prefix_with_hash(
            adapter,
            leaf,
            certificate,
            prefix_length,
            prefix_sha256,
            JsonlFamilyTerminalPrefixHash::SharedJsonlDomain,
            false,
        )
    }

    pub(super) fn forced_frozen_prefix_with_hash<R: JsonlFamilyRuntime<Error = E>>(
        adapter: &dyn JsonlFamilyAdapter<Runtime = R>,
        leaf: &JsonlFamilyLeaf<E>,
        certificate: &CertifiedSource,
        prefix_length: u64,
        prefix_sha256: [u8; 32],
        hash_kind: JsonlFamilyTerminalPrefixHash,
    ) -> JsonlResult<Self, E> {
        Self::frozen_prefix_with_hash(
            adapter,
            leaf,
            certificate,
            prefix_length,
            prefix_sha256,
            hash_kind,
            true,
        )
    }

    fn frozen_prefix_with_hash<R: JsonlFamilyRuntime<Error = E>>(
        adapter: &dyn JsonlFamilyAdapter<Runtime = R>,
        leaf: &JsonlFamilyLeaf<E>,
        certificate: &CertifiedSource,
        prefix_length: u64,
        prefix_sha256: [u8; 32],
        hash_kind: JsonlFamilyTerminalPrefixHash,
        force_authentication: bool,
    ) -> JsonlResult<Self, E> {
        if prefix_length > leaf.observation.length() {
            return Err(E::source_changed());
        }
        let opened = leaf.authority.open_file(&leaf.authority_path)?;
        let current = observe_opened_file_allow_append(&leaf.source_path, &opened)?;
        if !leaf.observation.admits_frozen_prefix_in(&current) {
            return Err(E::source_changed());
        }
        if current != leaf.observation || force_authentication {
            Self::authenticate_prefix(
                &leaf.source_path,
                &opened,
                &leaf.observation,
                prefix_length,
                prefix_sha256,
                hash_kind,
                force_authentication,
                leaf.identity_probe
                    .as_ref()
                    .and_then(|probe| probe.mutable_first_record),
            )?;
        }
        Self::bind_admitted_frozen_prefix(
            adapter,
            leaf,
            certificate,
            prefix_length,
            prefix_sha256,
            hash_kind,
            force_authentication,
        )
    }

    fn bind_admitted_frozen_prefix<R: JsonlFamilyRuntime<Error = E>>(
        adapter: &dyn JsonlFamilyAdapter<Runtime = R>,
        leaf: &JsonlFamilyLeaf<E>,
        certificate: &CertifiedSource,
        prefix_length: u64,
        prefix_sha256: [u8; 32],
        hash_kind: JsonlFamilyTerminalPrefixHash,
        force_authentication: bool,
    ) -> JsonlResult<Self, E> {
        if prefix_length > leaf.observation.length() {
            return Err(E::source_changed());
        }
        let mutable_first_record = leaf
            .identity_probe
            .as_ref()
            .and_then(|probe| probe.mutable_first_record);
        let physical = JsonlFamilyTerminalPhysicalBinding::FrozenPrefix {
            prefix_length,
            prefix_sha256,
            hash_kind,
            force_authentication,
            mutable_first_record,
        };
        let binding = JsonlFamilyTerminalLeafBinding::new(adapter, leaf, certificate, physical)?;
        Ok(Self::FrozenPrefix {
            binding: Some(binding),
            source_path: leaf.source_path.clone(),
            authority_path: leaf.authority_path.clone(),
            authority: Arc::clone(&leaf.authority),
            admitted: leaf.observation.clone(),
            prefix_length,
            prefix_sha256,
            hash_kind,
            force_authentication,
            mutable_first_record,
        })
    }

    pub fn exact_file<R: JsonlFamilyRuntime<Error = E>>(
        adapter: &dyn JsonlFamilyAdapter<Runtime = R>,
        leaf: &JsonlFamilyLeaf<E>,
        certificate: &CertifiedSource,
    ) -> JsonlResult<Self, E> {
        let mut proof = Self::exact_path(
            leaf.source_path.clone(),
            Arc::clone(&leaf.authority),
            leaf.authority_path.clone(),
        )?;
        let Self::ExactFile {
            binding,
            observation,
            ..
        } = &mut proof
        else {
            return Err(E::system_invariant(
                "exact JSONL proof constructor returned the wrong proof kind",
            ));
        };
        if observation != &leaf.observation {
            return Err(E::source_changed());
        }
        *binding = Some(JsonlFamilyTerminalLeafBinding::new(
            adapter,
            leaf,
            certificate,
            JsonlFamilyTerminalPhysicalBinding::ExactFile,
        )?);
        Ok(proof)
    }

    fn bind_admitted_exact_file<R: JsonlFamilyRuntime<Error = E>>(
        adapter: &dyn JsonlFamilyAdapter<Runtime = R>,
        leaf: &JsonlFamilyLeaf<E>,
        certificate: &CertifiedSource,
    ) -> JsonlResult<Self, E> {
        let binding = JsonlFamilyTerminalLeafBinding::new(
            adapter,
            leaf,
            certificate,
            JsonlFamilyTerminalPhysicalBinding::ExactFile,
        )?;
        Ok(Self::ExactFile {
            binding: Some(binding),
            source_path: leaf.source_path.clone(),
            authority_path: leaf.authority_path.clone(),
            authority: Arc::clone(&leaf.authority),
            observation: leaf.observation.clone(),
        })
    }

    /// Builds terminal evidence from a source whose admitted observation and
    /// persisted checkpoint are unchanged. Physical evidence remains bound
    /// and is revalidated by the normal terminal publication path.
    pub(super) fn unchanged<R: JsonlFamilyRuntime<Error = E>>(
        adapter: &dyn JsonlFamilyAdapter<Runtime = R>,
        leaf: &JsonlFamilyLeaf<E>,
        certificate: &CertifiedSource,
        checkpoint: &FamilyCheckpoint,
        authenticated_change_time_hint: bool,
    ) -> JsonlResult<Self, E> {
        let retained = checkpoint.physical.source_observation();
        let change_time_hint = retained.differs_only_by_change_identity(&leaf.observation);
        if authenticated_change_time_hint && !change_time_hint {
            return Err(E::system_invariant(
                "JSONL resident observation does not advance a change-time-only hint",
            ));
        }
        let force_authentication = change_time_hint && !authenticated_change_time_hint;
        if leaf.logical_eof().is_some() {
            let admitted_eof_sha256 = checkpoint
                .exact_admitted_eof_sha256()
                .ok_or_else(E::source_changed)?;
            return Self::bind_admitted_frozen_prefix(
                adapter,
                leaf,
                certificate,
                checkpoint.physical.admitted_length(),
                admitted_eof_sha256,
                JsonlFamilyTerminalPrefixHash::Sha256,
                true,
            );
        }
        if force_authentication {
            if let Some(admitted_eof_sha256) = checkpoint.exact_admitted_eof_sha256() {
                return Self::bind_admitted_frozen_prefix(
                    adapter,
                    leaf,
                    certificate,
                    retained.length(),
                    admitted_eof_sha256,
                    JsonlFamilyTerminalPrefixHash::Sha256,
                    true,
                );
            }
            if checkpoint.physical.complete_prefix_end() == retained.length() {
                return Self::bind_admitted_frozen_prefix(
                    adapter,
                    leaf,
                    certificate,
                    retained.length(),
                    *checkpoint.physical.complete_prefix_sha256(),
                    JsonlFamilyTerminalPrefixHash::SharedJsonlDomain,
                    true,
                );
            }
            return Err(E::source_changed());
        }
        if leaf.whole_record || !adapter.append_mode().certified_suffix() {
            if let Some(admitted_eof_sha256) = checkpoint.exact_admitted_eof_sha256() {
                return Self::bind_admitted_frozen_prefix(
                    adapter,
                    leaf,
                    certificate,
                    retained.length(),
                    admitted_eof_sha256,
                    JsonlFamilyTerminalPrefixHash::Sha256,
                    false,
                );
            }
            if checkpoint.physical.complete_prefix_end() == retained.length() {
                return Self::bind_admitted_frozen_prefix(
                    adapter,
                    leaf,
                    certificate,
                    retained.length(),
                    *checkpoint.physical.complete_prefix_sha256(),
                    JsonlFamilyTerminalPrefixHash::SharedJsonlDomain,
                    false,
                );
            }
            return Self::bind_admitted_exact_file(adapter, leaf, certificate);
        }
        if adapter.append_trust_contract() == JsonlFamilyAppendTrustContract::AppendOnlySameObjectV1
            && adapter.allows_direct_append_for_leaf(leaf)
        {
            return Self::bind_admitted_append_only_same_object_v1(
                adapter,
                leaf,
                certificate,
                checkpoint.physical.complete_prefix_end(),
                checkpoint.exact_admitted_eof_sha256(),
            );
        }
        let (prefix_length, prefix_sha256, hash_kind) =
            if let Some(admitted_eof_sha256) = checkpoint.exact_admitted_eof_sha256() {
                (
                    checkpoint.physical.source_observation().length(),
                    admitted_eof_sha256,
                    JsonlFamilyTerminalPrefixHash::Sha256,
                )
            } else {
                (
                    checkpoint.physical.complete_prefix_end(),
                    *checkpoint.physical.complete_prefix_sha256(),
                    JsonlFamilyTerminalPrefixHash::SharedJsonlDomain,
                )
            };
        Self::bind_admitted_frozen_prefix(
            adapter,
            leaf,
            certificate,
            prefix_length,
            prefix_sha256,
            hash_kind,
            false,
        )
    }

    pub fn exact_path(
        source_path: PathBuf,
        authority: Arc<ProviderSourceRoot<E>>,
        authority_path: PathBuf,
    ) -> JsonlResult<Self, E> {
        let opened = authority.open_file(&authority_path)?;
        Self::exact_opened_path(source_path, authority, authority_path, &opened)
    }

    /// Authenticates a previously read bounded prefix without granting source
    /// or inventory authority. Used by pending leaves and selection evidence.
    pub fn frozen_prefix_path(
        source_path: PathBuf,
        authority: Arc<ProviderSourceRoot<E>>,
        authority_path: PathBuf,
        admitted: JsonlFileObservation,
        prefix_sha256: [u8; 32],
    ) -> JsonlResult<Self, E> {
        Self::frozen_prefix_path_with_mutable_first_record(
            source_path,
            authority,
            authority_path,
            admitted,
            prefix_sha256,
            None,
        )
    }

    pub fn frozen_prefix_path_with_mutable_first_record(
        source_path: PathBuf,
        authority: Arc<ProviderSourceRoot<E>>,
        authority_path: PathBuf,
        admitted: JsonlFileObservation,
        prefix_sha256: [u8; 32],
        mutable_first_record: Option<JsonlMutableFirstRecord>,
    ) -> JsonlResult<Self, E> {
        if mutable_first_record.is_some()
            && admitted.length() < JsonlMutableFirstRecord::WIRE_BYTES as u64
        {
            return Err(E::invalid_payload(
                "JSONL mutable-first-record pending proof is shorter than the wire slot".to_owned(),
            ));
        }
        let proof = Self::FrozenPrefix {
            binding: None,
            source_path,
            authority_path,
            authority,
            prefix_length: admitted.length(),
            admitted,
            prefix_sha256,
            hash_kind: JsonlFamilyTerminalPrefixHash::Sha256,
            force_authentication: false,
            mutable_first_record,
        };
        proof.revalidate_dependency()?;
        Ok(proof)
    }

    /// Binds an exact terminal proof only when the reopened member is still
    /// the observation admitted by discovery. Rejected members need this
    /// constructor because they have no scan certificate to carry that fence.
    pub fn exact_admitted_path(
        source_path: PathBuf,
        authority: Arc<ProviderSourceRoot<E>>,
        authority_path: PathBuf,
        admitted: &JsonlFileObservation,
    ) -> JsonlResult<Self, E> {
        let opened = authority.open_file(&authority_path)?;
        let current = observe_opened_file_leaf(&source_path, &opened)?;
        if &current != admitted {
            return Err(E::source_changed());
        }
        opened.revalidate_leaf()?;
        Ok(Self::ExactFile {
            binding: None,
            source_path,
            authority_path,
            authority,
            observation: current,
        })
    }

    pub fn exact_opened_path(
        source_path: PathBuf,
        authority: Arc<ProviderSourceRoot<E>>,
        authority_path: PathBuf,
        opened: &OpenedProviderSourceFile<E>,
    ) -> JsonlResult<Self, E> {
        let observation = observe_opened_file_leaf(&source_path, opened)?;
        opened.revalidate_leaf()?;
        Ok(Self::ExactFile {
            binding: None,
            source_path,
            authority_path,
            authority,
            observation,
        })
    }

    fn physical_binding(&self) -> JsonlFamilyTerminalPhysicalBinding {
        match self {
            Self::AppendOnlySameObjectV1 {
                certified_prefix_end,
                admitted_eof_sha256,
                ..
            } => JsonlFamilyTerminalPhysicalBinding::AppendOnlySameObjectV1 {
                certified_prefix_end: *certified_prefix_end,
                admitted_eof_sha256: *admitted_eof_sha256,
            },
            Self::FrozenPrefix {
                prefix_length,
                prefix_sha256,
                hash_kind,
                force_authentication,
                mutable_first_record,
                ..
            } => JsonlFamilyTerminalPhysicalBinding::FrozenPrefix {
                prefix_length: *prefix_length,
                prefix_sha256: *prefix_sha256,
                hash_kind: *hash_kind,
                force_authentication: *force_authentication,
                mutable_first_record: *mutable_first_record,
            },
            Self::ExactFile { .. } => JsonlFamilyTerminalPhysicalBinding::ExactFile,
        }
    }

    fn binding(&self) -> Option<&JsonlFamilyTerminalLeafBinding> {
        match self {
            Self::AppendOnlySameObjectV1 { binding, .. }
            | Self::FrozenPrefix { binding, .. }
            | Self::ExactFile { binding, .. } => binding.as_ref(),
        }
    }

    pub(crate) fn validate_for<R: JsonlFamilyRuntime<Error = E>>(
        &self,
        adapter: &dyn JsonlFamilyAdapter<Runtime = R>,
        leaf: &JsonlFamilyLeaf<E>,
        certificate: &CertifiedSource,
    ) -> JsonlResult<(), E> {
        let expected = JsonlFamilyTerminalLeafBinding::new(
            adapter,
            leaf,
            certificate,
            self.physical_binding(),
        )?;
        if self.binding() != Some(&expected) || !self.route_matches_binding(&expected) {
            return Err(E::invalid_payload(
                "JSONL terminal proof is bound to another leaf or certificate".to_owned(),
            ));
        }
        Ok(())
    }

    pub(crate) fn revalidate_for(
        &self,
        certificate: &CertifiedSource,
    ) -> JsonlResult<JsonlFileObservation, E> {
        let binding = self.binding().ok_or_else(|| {
            E::invalid_payload(
                "JSONL leaf terminal proof has no leaf/certificate binding".to_owned(),
            )
        })?;
        binding.validate_certificate::<E>(certificate)?;
        if binding.physical != self.physical_binding() || !self.route_matches_binding(binding) {
            return Err(E::invalid_payload(
                "JSONL terminal proof binding changed before revalidation".to_owned(),
            ));
        }
        self.revalidate_physical()
    }

    pub fn revalidate_dependency(&self) -> JsonlResult<(), E> {
        if self.binding().is_some() {
            return Err(E::invalid_payload(
                "JSONL leaf proof cannot be reused as an exact dependency".to_owned(),
            ));
        }
        self.revalidate_physical().map(drop)
    }

    fn route_matches_binding(&self, binding: &JsonlFamilyTerminalLeafBinding) -> bool {
        match self {
            Self::AppendOnlySameObjectV1 {
                source_path,
                authority_path,
                authority,
                admitted,
                ..
            }
            | Self::FrozenPrefix {
                source_path,
                authority_path,
                authority,
                admitted,
                ..
            } => {
                source_path == &binding.source_path
                    && authority_path == &binding.authority_path
                    && authority.named_path() == binding.authority_root_path
                    && authority.authority_fingerprint() == binding.authority_root_fingerprint
                    && admitted == &binding.admitted
            }
            Self::ExactFile {
                source_path,
                authority_path,
                authority,
                observation,
                ..
            } => {
                source_path == &binding.source_path
                    && authority_path == &binding.authority_path
                    && authority.named_path() == binding.authority_root_path
                    && authority.authority_fingerprint() == binding.authority_root_fingerprint
                    && observation == &binding.admitted
            }
        }
    }

    fn open_admitted_file(
        authority: &ProviderSourceRoot<E>,
        authority_path: &std::path::Path,
    ) -> JsonlResult<OpenedProviderSourceFile<E>, E> {
        authority.open_file(authority_path).map_err(|error| {
            if error.is_not_found() {
                E::source_changed()
            } else {
                error
            }
        })
    }

    fn revalidate_physical(&self) -> JsonlResult<JsonlFileObservation, E> {
        match self {
            Self::AppendOnlySameObjectV1 {
                binding: _,
                source_path,
                authority_path,
                authority,
                admitted,
                certified_prefix_end,
                admitted_eof_sha256: _,
            } => {
                if *certified_prefix_end > admitted.length() {
                    return Err(E::source_changed());
                }
                let opened = Self::open_admitted_file(authority, authority_path)?;
                let current = observe_opened_file_allow_append(source_path, &opened)?;
                if !admitted.admits_frozen_prefix_in(&current) {
                    return Err(E::source_changed());
                }
                if &current != admitted && current.length() == admitted.length() {
                    Self::authenticate_append_only_dirty_hint(self, &opened)
                } else {
                    Ok(current)
                }
            }
            Self::FrozenPrefix {
                binding: _,
                source_path,
                authority_path,
                authority,
                admitted,
                prefix_length,
                prefix_sha256,
                hash_kind,
                force_authentication,
                mutable_first_record,
            } => {
                let opened = Self::open_admitted_file(authority, authority_path)?;
                Self::authenticate_prefix(
                    source_path,
                    &opened,
                    admitted,
                    *prefix_length,
                    *prefix_sha256,
                    *hash_kind,
                    *force_authentication,
                    *mutable_first_record,
                )
            }
            Self::ExactFile {
                binding: _,
                source_path,
                authority_path,
                authority,
                observation,
            } => {
                let opened = Self::open_admitted_file(authority, authority_path)?;
                let current = observe_opened_file_leaf(source_path, &opened)?;
                if current != *observation {
                    return Err(E::source_changed());
                }
                opened.revalidate_leaf()?;
                Ok(current)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn authenticate_prefix(
        source_path: &std::path::Path,
        opened: &OpenedProviderSourceFile<E>,
        admitted: &JsonlFileObservation,
        prefix_length: u64,
        prefix_sha256: [u8; 32],
        hash_kind: JsonlFamilyTerminalPrefixHash,
        force_authentication: bool,
        mutable_first_record: Option<JsonlMutableFirstRecord>,
    ) -> JsonlResult<JsonlFileObservation, E> {
        match (hash_kind, force_authentication) {
            (JsonlFamilyTerminalPrefixHash::Sha256, true) => authenticate_frozen_prefix_sha256(
                source_path,
                opened,
                admitted,
                prefix_length,
                prefix_sha256,
                mutable_first_record,
            ),
            (JsonlFamilyTerminalPrefixHash::Sha256, false) => revalidate_frozen_prefix_sha256(
                source_path,
                opened,
                admitted,
                prefix_length,
                prefix_sha256,
                mutable_first_record,
            ),
            (JsonlFamilyTerminalPrefixHash::SharedJsonlDomain, true) => authenticate_frozen_prefix(
                source_path,
                opened,
                admitted,
                prefix_length,
                prefix_sha256,
                mutable_first_record,
            ),
            (JsonlFamilyTerminalPrefixHash::SharedJsonlDomain, false) => revalidate_frozen_prefix(
                source_path,
                opened,
                admitted,
                prefix_length,
                prefix_sha256,
                mutable_first_record,
            ),
        }
    }

    fn authenticate_append_only_dirty_hint(
        proof: &Self,
        opened: &OpenedProviderSourceFile<E>,
    ) -> JsonlResult<JsonlFileObservation, E> {
        let Self::AppendOnlySameObjectV1 {
            binding,
            source_path,
            admitted,
            certified_prefix_end,
            admitted_eof_sha256,
            ..
        } = proof
        else {
            return Err(E::system_invariant(
                "JSONL append-only dirty-hint authentication received another proof kind",
            ));
        };
        if let Some(admitted_eof_sha256) = admitted_eof_sha256 {
            return authenticate_frozen_prefix_sha256(
                source_path,
                opened,
                admitted,
                admitted.length(),
                *admitted_eof_sha256,
                None,
            );
        }
        let binding = binding.as_ref().ok_or_else(|| {
            E::invalid_payload("JSONL append-only terminal proof lost its binding".to_owned())
        })?;
        if *certified_prefix_end != admitted.length() {
            return Err(E::source_changed());
        }
        authenticate_frozen_prefix(
            source_path,
            opened,
            admitted,
            *certified_prefix_end,
            binding.certified_prefix_digest,
            None,
        )
    }
}
