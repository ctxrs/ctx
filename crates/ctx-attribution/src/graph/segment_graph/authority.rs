//! Local Git authority resolved from checked work-graph records.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::git_executable::GitExecutable;
use crate::protocol::ResourceKind;
use crate::query::{Citation, QueryError, ResourceId};

use super::SegmentGraph;
use super::merge::{Lookup, graph_id};
use crate::graph::git::{
    CertifiedLiveRoot, ExactGitBlameFile, GitBlameAuthority, RepositoryWorktreeIdentity,
};
use crate::graph::segment::{
    AttributeValue, EvidenceRelationship, FILE_TOUCHED, REPOSITORY_LIVE_ACCESS, ServingRecord,
};

impl GitBlameAuthority for SegmentGraph {
    fn authorized_git_executable(&self) -> Option<&GitExecutable> {
        self.git_executable.as_ref()
    }

    fn exact_file_authority(&self, file_id: &ResourceId) -> Result<ExactGitBlameFile, QueryError> {
        let records = self.merged_records(
            FILE_TOUCHED,
            Lookup::Exact {
                repository: None,
                term: &file_id.0,
            },
        )?;
        let records = records
            .into_iter()
            .filter(|record| graph_id(&record.subject).as_deref() == Ok(file_id.0.as_str()))
            .filter(|record| record.subject.typed_kind().ok() == Some(ResourceKind::File))
            .filter(|record| record.grants_file_identity_authority())
            .collect::<Vec<_>>();
        if records.is_empty() {
            return Err(QueryError::RepositoryUnavailable);
        }

        let mut identity = None::<(String, String, Option<String>)>;
        let mut citations = BTreeMap::<String, Citation>::new();
        for record in &records {
            let current = (
                record
                    .subject
                    .display()
                    .map_err(|_| QueryError::RepositoryUnavailable)?,
                record.repository_id.clone(),
                record.subject.worktree_id.clone(),
            );
            if identity
                .as_ref()
                .is_some_and(|identity| identity != &current)
            {
                return Err(QueryError::RepositoryUnavailable);
            }
            identity = Some(current);
            for stored in record
                .citations
                .iter()
                .filter(|citation| citation.relationship == EvidenceRelationship::Supports)
            {
                let citation = self
                    .active_citations(std::slice::from_ref(stored))?
                    .pop()
                    .ok_or(QueryError::RepositoryUnavailable)?;
                if citations
                    .get(&stored.citation_id)
                    .is_some_and(|prior| prior != &citation)
                {
                    return Err(Self::query_error());
                }
                citations
                    .entry(stored.citation_id.clone())
                    .or_insert(citation);
            }
        }
        let core_citation = citations
            .into_values()
            .next()
            .ok_or(QueryError::RepositoryUnavailable)?;
        let (relative_path, repository_id, worktree_id) =
            identity.ok_or(QueryError::RepositoryUnavailable)?;
        Ok(ExactGitBlameFile {
            relative_path,
            repository: RepositoryWorktreeIdentity {
                repository_id,
                worktree_id,
            },
            core_citation,
        })
    }

    fn certified_live_root_candidates(
        &self,
        repository: &RepositoryWorktreeIdentity,
    ) -> Result<Vec<CertifiedLiveRoot>, QueryError> {
        let repository_id = &repository.repository_id;
        let worktree_id = repository.worktree_id.as_deref();
        self.scan_live_roots(
            REPOSITORY_LIVE_ACCESS,
            Lookup::Exact {
                repository: Some(&repository.repository_id),
                term: &repository.repository_id,
            },
            move |record| {
                record.repository_id == *repository_id
                    && record.subject.repository_id.as_deref() == Some(repository_id)
                    && worktree_id.is_none_or(|worktree| {
                        record.subject.worktree_id.as_deref() == Some(worktree)
                    })
            },
        )
    }

    fn revalidate_certified_live_root(
        &self,
        authorization: &CertifiedLiveRoot,
    ) -> Result<(), QueryError> {
        let roots = self.scan_live_roots(
            REPOSITORY_LIVE_ACCESS,
            Lookup::Exact {
                repository: None,
                term: &authorization.worktree_resource_id,
            },
            move |record| {
                if graph_id(&record.subject).as_deref()
                    != Ok(authorization.worktree_resource_id.as_str())
                {
                    return false;
                }
                match record.object.as_ref().map(graph_id) {
                    Some(Ok(repository)) => repository == authorization.repository_resource_id,
                    Some(Err(_)) => true,
                    None => false,
                }
            },
        )?;
        if roots.as_slice() == [authorization.clone()] {
            Ok(())
        } else {
            Err(QueryError::RepositoryUnavailable)
        }
    }
}

impl SegmentGraph {
    fn scan_live_roots(
        &self,
        family_name: &str,
        lookup: Lookup<'_>,
        mut matches: impl FnMut(&ServingRecord) -> bool,
    ) -> Result<Vec<CertifiedLiveRoot>, QueryError> {
        let latest_observed = RefCell::new(BTreeMap::<(String, String), i64>::new());
        let seen_roots = RefCell::new(BTreeMap::<RootKey, ()>::new());
        let mut roots = Vec::new();
        let mut work = super::merge::QueryWork::new();
        let mut should_probe = |record: &ServingRecord| {
            if !matches(record) || !record.grants_live_repository_access() {
                return false;
            }
            let Some(key) = resource_key_from_record(record) else {
                return true;
            };
            should_probe_root(
                record,
                latest_observed.borrow().get(&key).copied(),
                &seen_roots,
            )
        };
        self.scan_selected_records_reverse_with_work(
            family_name,
            lookup,
            &mut work,
            &mut should_probe,
            &mut |record| {
                if let Some(root) = self.root_from_record(&record)? {
                    let key = (
                        root.worktree_resource_id.clone(),
                        root.repository_resource_id.clone(),
                    );
                    latest_observed
                        .borrow_mut()
                        .entry(key)
                        .and_modify(|latest| *latest = (*latest).max(root.observed_at_unix_ms))
                        .or_insert(root.observed_at_unix_ms);
                    seen_roots
                        .borrow_mut()
                        .insert(root_key_from_record(&record, root.observed_at_unix_ms), ());
                    roots.push(root);
                }
                Ok(super::merge::ScanControl::Continue)
            },
        )?;
        latest_roots(roots)
    }

    fn root_from_record(
        &self,
        record: &ServingRecord,
    ) -> Result<Option<CertifiedLiveRoot>, QueryError> {
        if !record.grants_live_repository_access() {
            return Ok(None);
        }
        let Some(repository) = record.object.as_ref() else {
            return Ok(None);
        };
        if record.subject.typed_kind().ok() != Some(ResourceKind::Worktree)
            || repository.typed_kind().ok() != Some(ResourceKind::Repository)
        {
            return Ok(None);
        }
        // A structural Flat record is insufficient for live authority: require
        // at least one exact active-generation supporting Core citation.
        let supporting = record
            .citations
            .iter()
            .filter(|citation| citation.relationship == EvidenceRelationship::Supports)
            .cloned()
            .collect::<Vec<_>>();
        if supporting.is_empty() {
            return Ok(None);
        }
        let _ = self.active_citations(&supporting)?;
        let Some(AttributeValue::String(local_root)) = record.attributes.get("local_root") else {
            return Err(Self::query_error());
        };
        let Some(AttributeValue::String(fingerprint)) =
            record.attributes.get("locator_fingerprint")
        else {
            return Err(Self::query_error());
        };
        let Some(AttributeValue::Integer(observed_at_unix_ms)) =
            record.attributes.get("observed_at_unix_ms")
        else {
            return Err(Self::query_error());
        };
        Ok(Some(CertifiedLiveRoot {
            worktree_resource_id: graph_id(&record.subject)?,
            repository_resource_id: graph_id(repository)?,
            path: PathBuf::from(local_root),
            security_geometry_fingerprint: fingerprint.clone(),
            observed_at_unix_ms: *observed_at_unix_ms,
        }))
    }
}

type RootKey = (String, String, PathBuf, String, i64);

fn observed_at(record: &ServingRecord) -> Option<i64> {
    match record.attributes.get("observed_at_unix_ms") {
        Some(AttributeValue::Integer(value)) => Some(*value),
        _ => None,
    }
}

fn resource_key_from_record(record: &ServingRecord) -> Option<(String, String)> {
    Some((
        graph_id(&record.subject).ok()?,
        graph_id(record.object.as_ref()?).ok()?,
    ))
}

fn should_probe_root(
    record: &ServingRecord,
    latest: Option<i64>,
    seen: &RefCell<BTreeMap<RootKey, ()>>,
) -> bool {
    let Some(observed) = observed_at(record) else {
        return true;
    };
    match latest {
        None => true,
        Some(latest) if observed > latest => true,
        Some(latest) if observed < latest => false,
        Some(_) => !seen
            .borrow()
            .contains_key(&root_key_from_record(record, observed)),
    }
}

fn root_key_from_record(record: &ServingRecord, observed_at_unix_ms: i64) -> RootKey {
    (
        record.subject.graph_id().unwrap_or_default(),
        record
            .object
            .as_ref()
            .and_then(|resource| resource.graph_id().ok())
            .unwrap_or_default(),
        PathBuf::from(attribute_string(record, "local_root")),
        attribute_string(record, "locator_fingerprint"),
        observed_at_unix_ms,
    )
}

fn attribute_string(record: &ServingRecord, key: &str) -> String {
    match record.attributes.get(key) {
        Some(AttributeValue::String(value)) => value.clone(),
        _ => String::new(),
    }
}

fn latest_roots(roots: Vec<CertifiedLiveRoot>) -> Result<Vec<CertifiedLiveRoot>, QueryError> {
    let mut latest_by_worktree = BTreeMap::<(String, String), i64>::new();
    for root in &roots {
        latest_by_worktree
            .entry((
                root.worktree_resource_id.clone(),
                root.repository_resource_id.clone(),
            ))
            .and_modify(|latest| *latest = (*latest).max(root.observed_at_unix_ms))
            .or_insert(root.observed_at_unix_ms);
    }
    let mut unique = BTreeMap::<RootKey, CertifiedLiveRoot>::new();
    for root in roots {
        let worktree = (
            root.worktree_resource_id.clone(),
            root.repository_resource_id.clone(),
        );
        if latest_by_worktree.get(&worktree) != Some(&root.observed_at_unix_ms) {
            continue;
        }
        let key = (
            root.worktree_resource_id.clone(),
            root.repository_resource_id.clone(),
            root.path.clone(),
            root.security_geometry_fingerprint.clone(),
            root.observed_at_unix_ms,
        );
        unique.entry(key).or_insert(root);
    }
    Ok(unique.into_values().collect())
}
