use std::path::PathBuf;

use ctx_history_core::{CertifiedSource, SourceKey};
use sha2::{Digest, Sha256};

use super::super::super::{
    JsonlFamilyError, JsonlFamilyRuntime, JsonlFileObservation, JsonlMutableFirstRecord,
    JsonlResult, JsonlRuntimeError,
};
use super::super::{
    binding_digest, contract_error, JsonlFamilyAdapter, JsonlFamilyAppendMode,
    JsonlFamilyAppendTrustContract, JsonlFamilyLeaf, FAMILY_POLICY_REVISION,
};
use super::{JsonlFamilyTerminalPhysicalBinding, TERMINAL_CERTIFICATE_BINDING_DOMAIN};

#[derive(Debug, Clone, PartialEq, Eq)]
#[doc(hidden)]
pub struct JsonlFamilyTerminalLeafBinding {
    pub(super) source: SourceKey,
    pub(super) source_path: PathBuf,
    pub(super) authority_root_path: PathBuf,
    pub(super) authority_root_fingerprint: [u8; 32],
    pub(super) authority_path: PathBuf,
    pub(super) admitted: JsonlFileObservation,
    pub(super) leaf_binding_sha256: [u8; 32],
    pub(super) whole_record: bool,
    pub(super) parser_revision: String,
    pub(super) event_identity_revision: String,
    pub(super) append_mode: JsonlFamilyAppendMode,
    pub(super) family_policy_revision: &'static str,
    pub(super) certificate_sha256: [u8; 32],
    pub(super) certified_prefix_end: u64,
    pub(super) certified_prefix_digest: [u8; 32],
    pub(super) checkpoint_kind: Option<String>,
    pub(super) checkpoint_sha256: Option<[u8; 32]>,
    pub(super) physical: JsonlFamilyTerminalPhysicalBinding,
}

impl JsonlFamilyTerminalLeafBinding {
    pub(super) fn new<R: JsonlFamilyRuntime>(
        adapter: &dyn JsonlFamilyAdapter<Runtime = R>,
        leaf: &JsonlFamilyLeaf<JsonlRuntimeError<R>>,
        certificate: &CertifiedSource,
        physical: JsonlFamilyTerminalPhysicalBinding,
    ) -> JsonlResult<Self, JsonlRuntimeError<R>> {
        if matches!(
            &physical,
            JsonlFamilyTerminalPhysicalBinding::AppendOnlySameObjectV1 { .. }
        ) && (adapter.append_trust_contract()
            != JsonlFamilyAppendTrustContract::AppendOnlySameObjectV1
            || !adapter.allows_direct_append_for_leaf(leaf)
            || leaf.whole_record
            || !adapter.append_mode().certified_suffix())
        {
            return Err(JsonlRuntimeError::<R>::invalid_payload(
                "JSONL append-only terminal proof is not authorized for this leaf".to_owned(),
            ));
        }
        let mutable_first_record = leaf
            .identity_probe
            .as_ref()
            .and_then(|probe| probe.mutable_first_record);
        match &physical {
            JsonlFamilyTerminalPhysicalBinding::FrozenPrefix {
                prefix_length,
                mutable_first_record: proof_policy,
                ..
            } if *proof_policy == mutable_first_record
                && (proof_policy.is_none()
                    || *prefix_length >= JsonlMutableFirstRecord::WIRE_BYTES as u64) => {}
            JsonlFamilyTerminalPhysicalBinding::FrozenPrefix { .. } => {
                return Err(JsonlRuntimeError::<R>::invalid_payload(
                    "JSONL mutable-first-record proof does not match its identity probe".to_owned(),
                ));
            }
            _ if mutable_first_record.is_some() => {
                return Err(JsonlRuntimeError::<R>::invalid_payload(
                    "mutable JSONL metadata requires exact suffix authentication".to_owned(),
                ));
            }
            _ => {}
        }
        certificate
            .validate_contract()
            .map_err(contract_error::<JsonlRuntimeError<R>>)?;
        leaf.source
            .validate_exact_descriptor(certificate.observation().source())
            .map_err(contract_error::<JsonlRuntimeError<R>>)?;
        if certificate.parser_revision() != adapter.parser_revision() {
            return Err(JsonlRuntimeError::<R>::invalid_payload(
                "JSONL terminal proof parser revision does not match its adapter".to_owned(),
            ));
        }
        let checkpoint_kind = certificate
            .frontier()
            .map(|frontier| frontier.checkpoint_kind().to_owned());
        let checkpoint_sha256 = certificate
            .frontier()
            .map(|frontier| {
                let encoded = serde_json::to_vec(frontier.checkpoint())?;
                Ok::<[u8; 32], JsonlRuntimeError<R>>(Sha256::digest(encoded).into())
            })
            .transpose()?;
        Ok(Self {
            source: leaf.source.clone(),
            source_path: leaf.source_path.clone(),
            authority_root_path: leaf.authority.named_path().to_path_buf(),
            authority_root_fingerprint: leaf.authority.authority_fingerprint(),
            authority_path: leaf.authority_path.clone(),
            admitted: leaf.observation.clone(),
            leaf_binding_sha256: binding_digest(leaf)?,
            whole_record: leaf.whole_record,
            parser_revision: adapter.parser_revision().to_owned(),
            event_identity_revision: adapter.event_identity_revision().to_owned(),
            append_mode: adapter.append_mode(),
            family_policy_revision: FAMILY_POLICY_REVISION,
            certificate_sha256: terminal_certificate_binding::<JsonlRuntimeError<R>>(certificate)?,
            certified_prefix_end: certificate.counts().certified_bytes,
            certified_prefix_digest: *certificate.content_digest(),
            checkpoint_kind,
            checkpoint_sha256,
            physical,
        })
    }

    pub(super) fn validate_certificate<E: JsonlFamilyError>(
        &self,
        certificate: &CertifiedSource,
    ) -> JsonlResult<(), E> {
        certificate
            .validate_contract()
            .map_err(contract_error::<E>)?;
        self.source
            .validate_exact_descriptor(certificate.observation().source())
            .map_err(contract_error::<E>)?;
        if self.parser_revision != certificate.parser_revision()
            || self.certificate_sha256 != terminal_certificate_binding::<E>(certificate)?
            || self.certified_prefix_end != certificate.counts().certified_bytes
            || self.certified_prefix_digest != *certificate.content_digest()
        {
            return Err(E::invalid_payload(
                "JSONL terminal proof does not match its certified source".to_owned(),
            ));
        }
        Ok(())
    }
}

fn terminal_certificate_binding<E: JsonlFamilyError>(
    certificate: &CertifiedSource,
) -> JsonlResult<[u8; 32], E> {
    let encoded = serde_json::to_vec(certificate)?;
    let mut digest = Sha256::new();
    digest.update(TERMINAL_CERTIFICATE_BINDING_DOMAIN);
    digest.update((encoded.len() as u64).to_be_bytes());
    digest.update(encoded);
    Ok(digest.finalize().into())
}
