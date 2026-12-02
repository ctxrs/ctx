use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonlFamilyAppendTrustContract {
    StrictPrefixAuthentication,
    /// Provider-owned rollout files retain one trusted object and promise only
    /// append growth. This contract is versioned so broadening it requires an
    /// explicit compatibility decision.
    AppendOnlySameObjectV1,
}

/// Content-free physical membership observed at admission or at the terminal
/// fence. Source hints are optional and are used only to recognize a deleted
/// logical source that reappears at a new physical route under frozen mode.
#[derive(Debug)]
pub struct JsonlFamilyMembershipObservation<E: JsonlFamilyError> {
    root_missing: bool,
    routes: BTreeMap<PathBuf, JsonlFamilyMembershipRoute<E>>,
    source_hints: HashMap<PathBuf, SourceKey>,
    ignored_non_candidate_routes: BTreeSet<PathBuf>,
    unidentified_routes: BTreeSet<PathBuf>,
    unobserved_routes: BTreeSet<PathBuf>,
}

#[derive(Debug)]
struct JsonlFamilyMembershipRoute<E: JsonlFamilyError> {
    authority: Arc<ProviderSourceRoot<E>>,
    authority_path: PathBuf,
}

type UnobservedMembershipRoutes = BTreeMap<PathBuf, BTreeSet<PathBuf>>;

impl<E: JsonlFamilyError> JsonlFamilyMembershipObservation<E> {
    pub fn observe(root: &Path, opening: &JsonlFamilyInventory<E>) -> JsonlResult<Self, E> {
        if opening.root_missing {
            return match open_provider_source_path::<E>(root) {
                Err(error) if error.is_not_found() => Ok(Self {
                    root_missing: true,
                    routes: BTreeMap::new(),
                    source_hints: HashMap::new(),
                    ignored_non_candidate_routes: BTreeSet::new(),
                    unidentified_routes: BTreeSet::new(),
                    unobserved_routes: BTreeSet::new(),
                }),
                Ok(_) => Err(E::source_changed()),
                Err(error) => Err(error),
            };
        }

        let absolute_root = std::path::absolute(root)?;
        if let Some(member) = opening
            .members
            .iter()
            .find(|member| member.source_path() == absolute_root)
        {
            return Self::observe_member(member, opening);
        }
        Self::observe_authorities(opening)
    }

    pub fn observe_authorities(opening: &JsonlFamilyInventory<E>) -> JsonlResult<Self, E> {
        Self::observe_authorities_with_snapshots(opening, false)
    }

    /// Observes individually bounded directory snapshots. Providers must bind
    /// new native identities and reject new aliases before admitting additions.
    pub fn observe_frozen_authorities(opening: &JsonlFamilyInventory<E>) -> JsonlResult<Self, E> {
        Self::observe_authorities_with_snapshots(opening, true)
    }

    /// Observes a provider's freshly enumerated, bounded physical workset.
    /// The provider must include every selected route, including new and
    /// unreadable members. This preserves a finite native layout without
    /// recursively opening unrelated directories under its root authority.
    pub fn observe_selected_paths(
        opening: &JsonlFamilyInventory<E>,
        paths: impl IntoIterator<Item = PathBuf>,
    ) -> JsonlResult<Self, E> {
        let mut routes = BTreeMap::new();
        let unobserved = unobserved_membership_routes(opening)?;
        let opening_paths = opening
            .members
            .iter()
            .map(JsonlFamilyInventoryMember::source_path)
            .collect::<BTreeSet<_>>();
        for path in paths {
            let path = std::path::absolute(path)?;
            check_membership_path::<E>(&path)?;
            if routes.len() >= ctx_history_source_io::PROVIDER_JSONL_INVENTORY_MAX_ELIGIBLE_PATHS {
                return Err(E::invalid_payload(
                    "JSONL selected membership exceeds the inventory bound".to_owned(),
                ));
            }
            let mut candidates = opening.authorities.iter().filter_map(|authority| {
                path.strip_prefix(authority.named_path())
                    .ok()
                    .map(|relative| (authority, relative))
            });
            let (authority, relative) = candidates.next().ok_or_else(|| {
                E::invalid_payload(
                    "JSONL selected member escaped its retained authority".to_owned(),
                )
            })?;
            if candidates.next().is_some() {
                return Err(E::invalid_payload(
                    "JSONL selected member has ambiguous authorities".to_owned(),
                ));
            }
            if unobserved
                .get(authority.named_path())
                .is_some_and(|paths| paths.contains(relative))
            {
                observe_unopened_member(authority, relative)?;
            } else {
                match authority.open_file(relative) {
                    Ok(opened) => opened.revalidate_same_object()?,
                    Err(error) if error.is_not_found() => return Err(E::source_changed()),
                    Err(error)
                        if !opening_paths.contains(path.as_path())
                            && (error.is_ignorable_membership_entry()
                                || error.is_source_unavailable()
                                || error.is_permission_denied()) =>
                    {
                        observe_unopened_member(authority, relative)?;
                    }
                    Err(error) => return Err(error),
                }
            }
            let route = JsonlFamilyMembershipRoute {
                authority: Arc::clone(authority),
                authority_path: relative.to_path_buf(),
            };
            if routes.insert(path, route).is_some() {
                return Err(E::invalid_payload(
                    "JSONL selected membership contains a duplicate route".to_owned(),
                ));
            }
        }
        for authority in &opening.authorities {
            authority.revalidate_same_object()?;
        }
        Self::from_routes(routes, opening)
    }

    fn observe_authorities_with_snapshots(
        opening: &JsonlFamilyInventory<E>,
        frozen: bool,
    ) -> JsonlResult<Self, E> {
        let mut state = JsonlFamilyMembershipState::default();
        let unobserved_routes = unobserved_membership_routes(opening)?;
        let opening_paths = opening
            .members
            .iter()
            .map(|member| member.source_path().to_path_buf())
            .collect::<BTreeSet<_>>();
        for authority in &opening.authorities {
            let directory = authority.directory()?;
            observe_membership_directory(
                &directory,
                0,
                &mut state,
                &unobserved_routes,
                &opening_paths,
                frozen,
            )?;
            authority.revalidate_same_object()?;
        }
        Self::from_routes(state.routes, opening)
    }

    fn observe_member(
        member: &JsonlFamilyInventoryMember<E>,
        opening: &JsonlFamilyInventory<E>,
    ) -> JsonlResult<Self, E> {
        let (source_path, authority_path, authority) = match member {
            JsonlFamilyInventoryMember::Accepted { leaf, .. } => (
                leaf.source_path.as_path(),
                leaf.authority_path.as_path(),
                Arc::clone(&leaf.authority),
            ),
            JsonlFamilyInventoryMember::Quarantined { leaf, .. } => (
                leaf.source_path.as_path(),
                leaf.authority_path.as_path(),
                Arc::clone(exact_member_authority(
                    &opening.authorities,
                    &leaf.source_path,
                    &leaf.authority_path,
                )?),
            ),
            JsonlFamilyInventoryMember::Pending { leaf, .. } => (
                leaf.source_path.as_path(),
                leaf.authority_path.as_path(),
                Arc::clone(exact_member_authority(
                    &opening.authorities,
                    &leaf.source_path,
                    &leaf.authority_path,
                )?),
            ),
        };
        check_membership_path::<E>(source_path)?;
        if authority_path.components().count()
            > PROVIDER_JSONL_INVENTORY_MAX_DEPTH.saturating_add(1)
        {
            return Err(E::invalid_payload(
                "JSONL membership path depth exceeds the provider inventory bound".to_owned(),
            ));
        }
        let mut routes = BTreeMap::new();
        if matches!(
            member,
            JsonlFamilyInventoryMember::Quarantined { leaf, .. } if leaf.observation.is_none()
        ) {
            observe_unopened_member(&authority, authority_path)?;
        } else {
            let opened = authority.open_file(authority_path)?;
            opened.revalidate_same_object()?;
        }
        routes.insert(
            source_path.to_path_buf(),
            JsonlFamilyMembershipRoute {
                authority,
                authority_path: authority_path.to_path_buf(),
            },
        );
        Self::from_routes(routes, opening)
    }

    fn from_routes(
        routes: BTreeMap<PathBuf, JsonlFamilyMembershipRoute<E>>,
        opening: &JsonlFamilyInventory<E>,
    ) -> JsonlResult<Self, E> {
        let source_hints = opening
            .members
            .iter()
            .filter(|member| routes.contains_key(member.source_path()))
            .filter_map(|member| {
                member
                    .source()
                    .map(|source| (member.source_path().to_path_buf(), source.clone()))
            })
            .collect();
        let unobserved_routes = opening
            .members
            .iter()
            .filter_map(|member| match member {
                JsonlFamilyInventoryMember::Quarantined { leaf, .. }
                    if leaf.observation.is_none() =>
                {
                    Some(leaf.source_path.clone())
                }
                _ => None,
            })
            .collect();
        Ok(Self {
            root_missing: false,
            routes,
            source_hints,
            ignored_non_candidate_routes: BTreeSet::new(),
            unidentified_routes: BTreeSet::new(),
            unobserved_routes,
        })
    }

    pub fn unbound_routes(
        &self,
    ) -> impl Iterator<Item = (&Path, Arc<ProviderSourceRoot<E>>, &Path)> {
        self.routes
            .iter()
            .filter(|(path, _)| !self.source_hints.contains_key(*path))
            .map(|(path, route)| {
                (
                    path.as_path(),
                    Arc::clone(&route.authority),
                    route.authority_path.as_path(),
                )
            })
    }

    /// Clears a provisional opening source hint (for example a filename-stem
    /// fallback bound to a `0`-byte or incomplete-header rollout) so terminal
    /// membership re-probes the route as unbound.
    pub fn clear_provisional_source_hint(&mut self, path: &Path) {
        self.source_hints.remove(path);
    }

    /// Records an observed opening route whose logical session identity is
    /// still unknown at terminal fencing, so staged deletions fail closed while
    /// normal refreshes without deletions still proceed.
    pub fn mark_unidentified_route(&mut self, path: &Path) {
        if self.routes.contains_key(path) && !self.source_hints.contains_key(path) {
            self.unidentified_routes.insert(path.to_path_buf());
        }
    }

    pub fn bind_source_hint(&mut self, path: PathBuf, source: SourceKey) {
        if self.routes.contains_key(&path) {
            self.ignored_non_candidate_routes.remove(&path);
            self.unidentified_routes.remove(&path);
            self.source_hints.insert(path, source);
        }
    }

    /// Marks an observed route as proven outside the provider's transcript
    /// layout (for example a non-transcript `.jsonl` file outside a project's
    /// session hierarchy), so it does not fail closed when deletions are staged.
    pub fn ignore_non_candidate_route(&mut self, path: &Path) {
        if self.routes.contains_key(path) && !self.source_hints.contains_key(path) {
            self.unidentified_routes.remove(path);
            self.ignored_non_candidate_routes.insert(path.to_path_buf());
        }
    }

    pub(super) fn unobserved_routes_present(&self) -> bool {
        self.unobserved_routes
            .iter()
            .all(|path| self.routes.contains_key(path))
    }

    pub(super) fn admits(
        &self,
        current: &Self,
        mode: JsonlFamilyInventoryMode,
        expected_sources: &HashMap<[u8; 32], TerminalSourceEvidence<E>>,
        owned_sources: &HashMap<[u8; 32], SourceKey>,
    ) -> bool {
        if self.root_missing != current.root_missing {
            return false;
        }
        match mode {
            JsonlFamilyInventoryMode::Exact => self.routes.keys().eq(current.routes.keys()),
            JsonlFamilyInventoryMode::FrozenOpeningAllowAdditions => {
                if !self
                    .unobserved_routes
                    .iter()
                    .all(|path| current.routes.contains_key(path))
                {
                    return false;
                }
                let deletions_staged = owned_sources
                    .keys()
                    .any(|digest| !expected_sources.contains_key(digest));
                if deletions_staged {
                    let has_unidentified_addition = current.routes.keys().any(|path| {
                        !self.routes.contains_key(path)
                            && !current.source_hints.contains_key(path)
                            && !current.ignored_non_candidate_routes.contains(path)
                    });
                    let has_unidentified_route = current
                        .unidentified_routes
                        .iter()
                        .any(|path| current.routes.contains_key(path));
                    if has_unidentified_addition || has_unidentified_route {
                        return false;
                    }
                }
                current.source_hints.values().all(|source| {
                    let digest = source.exact_descriptor_digest();
                    !owned_sources
                        .get(&digest)
                        .is_some_and(|owned| owned.exact_descriptor_eq(source))
                        || expected_sources.contains_key(&digest)
                })
            }
        }
    }
}

impl<E: JsonlFamilyError> Clone for JsonlFamilyMembershipRoute<E> {
    fn clone(&self) -> Self {
        Self {
            authority: Arc::clone(&self.authority),
            authority_path: self.authority_path.clone(),
        }
    }
}

impl<E: JsonlFamilyError> Clone for JsonlFamilyMembershipObservation<E> {
    fn clone(&self) -> Self {
        Self {
            root_missing: self.root_missing,
            routes: self.routes.clone(),
            source_hints: self.source_hints.clone(),
            ignored_non_candidate_routes: self.ignored_non_candidate_routes.clone(),
            unidentified_routes: self.unidentified_routes.clone(),
            unobserved_routes: self.unobserved_routes.clone(),
        }
    }
}

struct JsonlFamilyMembershipState<E: JsonlFamilyError> {
    directories: usize,
    entries: usize,
    routes: BTreeMap<PathBuf, JsonlFamilyMembershipRoute<E>>,
}

impl<E: JsonlFamilyError> Default for JsonlFamilyMembershipState<E> {
    fn default() -> Self {
        Self {
            directories: 0,
            entries: 0,
            routes: BTreeMap::new(),
        }
    }
}

fn is_frozen_membership_candidate(source_path: &Path, opening_paths: &BTreeSet<PathBuf>) -> bool {
    source_path
        .extension()
        .and_then(|extension| extension.to_str())
        == Some("jsonl")
        || source_path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(".jsonl.zstd") || name.ends_with(".jsonl.zst"))
        || opening_paths.contains(source_path)
}

fn is_exact_membership_candidate(source_path: &Path) -> bool {
    source_path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| matches!(extension, "json" | "jsonl"))
        || source_path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(".jsonl.zstd") || name.ends_with(".jsonl.zst"))
}

fn observe_membership_directory<E: JsonlFamilyError>(
    directory: &ProviderSourceDirectory<E>,
    depth: usize,
    state: &mut JsonlFamilyMembershipState<E>,
    unobserved_routes: &UnobservedMembershipRoutes,
    opening_paths: &BTreeSet<PathBuf>,
    frozen: bool,
) -> JsonlResult<(), E> {
    if depth > PROVIDER_JSONL_INVENTORY_MAX_DEPTH {
        return Err(E::invalid_payload(
            "JSONL membership directory depth exceeds the provider inventory bound".to_owned(),
        ));
    }
    state.directories = state.directories.saturating_add(1);
    if state.directories > PROVIDER_JSONL_INVENTORY_MAX_DIRECTORIES {
        return Err(E::invalid_payload(
            "JSONL membership directory count exceeds the provider inventory bound".to_owned(),
        ));
    }

    // Bound enumeration before the platform helper allocates the child list.
    let remaining = PROVIDER_JSONL_INVENTORY_MAX_METADATA_ENTRIES
        .checked_sub(state.entries)
        .ok_or_else(|| {
            E::invalid_payload(
                "JSONL membership entry count exceeds the provider inventory bound".to_owned(),
            )
        })?;
    let children = if frozen {
        directory.entries_snapshot(remaining)?
    } else {
        directory.entries(remaining)?
    };
    state.entries = state
        .entries
        .checked_add(children.len())
        .ok_or_else(|| E::invalid_payload("JSONL membership entry count overflowed".to_owned()))?;

    for name in children {
        let authority_path = directory.relative_path().join(&name);
        let authority = directory.authority_root();
        let source_path = authority.named_path().join(&authority_path);
        check_membership_path::<E>(&source_path)?;
        if unobserved_routes
            .get(authority.named_path())
            .is_some_and(|routes| routes.contains(&authority_path))
        {
            if state
                .routes
                .insert(
                    source_path,
                    JsonlFamilyMembershipRoute {
                        authority: Arc::new(authority),
                        authority_path,
                    },
                )
                .is_some()
            {
                return Err(E::invalid_payload(
                    "JSONL membership contains a duplicate authority route".to_owned(),
                ));
            }
            continue;
        }
        let is_candidate = if frozen {
            is_frozen_membership_candidate(&source_path, opening_paths)
        } else {
            is_exact_membership_candidate(&source_path)
        };
        let opened = match directory.open_child(&name) {
            Ok(opened) => opened,
            // Under frozen snapshots, transient unselected entries (`.tmp`,
            // lock files, atomic-renamed non-transcript JSON sidecars) may
            // vanish between enumeration and open. A disappearing candidate
            // fails closed as retryable `SourceChanged`.
            Err(error) if frozen && error.is_not_found() => {
                if is_candidate {
                    return Err(E::source_changed());
                }
                continue;
            }
            // Admission never admits a link-like or non-regular route (a
            // selected transcript that is a link fails admission), so
            // skipping here only ever drops non-route entries or a route that
            // changed into a link after admission; that change drops out of
            // the observed route set and fails the membership comparison as a
            // source change.
            Err(error) if error.is_ignorable_membership_entry() => {
                continue;
            }
            // A newly appearing unreadable candidate file stays in `routes`
            // without a source hint so staged deletions fail closed while
            // non-deletion refreshes still publish healthy peers.
            Err(error)
                if frozen
                    && is_candidate
                    && !opening_paths.contains(&source_path)
                    && (error.is_source_unavailable() || error.is_permission_denied())
                    && std::fs::symlink_metadata(&source_path)
                        .is_ok_and(|metadata| !metadata.is_dir()) =>
            {
                if state
                    .routes
                    .insert(
                        source_path,
                        JsonlFamilyMembershipRoute {
                            authority: Arc::new(authority),
                            authority_path,
                        },
                    )
                    .is_some()
                {
                    return Err(E::invalid_payload(
                        "JSONL membership contains a duplicate authority route".to_owned(),
                    ));
                }
                continue;
            }
            Err(error) => return Err(error),
        };
        match opened {
            OpenedProviderSourcePath::Directory(child) => {
                observe_membership_directory(
                    &child,
                    depth.saturating_add(1),
                    state,
                    unobserved_routes,
                    opening_paths,
                    frozen,
                )?;
            }
            OpenedProviderSourcePath::File(opened) if is_candidate => {
                opened.revalidate_same_object_leaf()?;
                if state
                    .routes
                    .insert(
                        source_path,
                        JsonlFamilyMembershipRoute {
                            authority: Arc::new(authority),
                            authority_path,
                        },
                    )
                    .is_some()
                {
                    return Err(E::invalid_payload(
                        "JSONL membership contains a duplicate authority route".to_owned(),
                    ));
                }
            }
            OpenedProviderSourcePath::File(_) => {}
        }
    }
    // The root directory capability predates admission, so its exact metadata
    // stamp legitimately changes when frozen-mode writers add or remove a
    // child. The retained authority fence below proves root identity; exact
    // inventories additionally compare the root's full admission stamp before
    // and after this walk. Descendant directories were opened by this walk and
    // can therefore use an exact enumeration fence.
    if frozen {
        directory.revalidate_same_object()?;
    } else if depth > 0 {
        directory.revalidate()?;
    }
    Ok(())
}

fn unobserved_membership_routes<E: JsonlFamilyError>(
    opening: &JsonlFamilyInventory<E>,
) -> JsonlResult<UnobservedMembershipRoutes, E> {
    let mut routes = BTreeMap::<PathBuf, BTreeSet<PathBuf>>::new();
    for member in &opening.members {
        let JsonlFamilyInventoryMember::Quarantined { leaf, .. } = member else {
            continue;
        };
        if leaf.observation.is_some() {
            continue;
        }
        let authority = exact_member_authority(
            &opening.authorities,
            &leaf.source_path,
            &leaf.authority_path,
        )?;
        routes
            .entry(authority.named_path().to_path_buf())
            .or_default()
            .insert(leaf.authority_path.clone());
    }
    Ok(routes)
}

fn observe_unopened_member<E: JsonlFamilyError>(
    authority: &ProviderSourceRoot<E>,
    authority_path: &Path,
) -> JsonlResult<(), E> {
    let name = authority_path.file_name().ok_or_else(|| {
        E::invalid_payload("unobserved JSONL membership path has no file name".to_owned())
    })?;
    let parent = authority_path.parent().unwrap_or_else(|| Path::new(""));
    let directory = authority.open_directory(parent)?;
    let children = directory.entries_snapshot(PROVIDER_JSONL_INVENTORY_MAX_METADATA_ENTRIES)?;
    if !children.iter().any(|child| child == name) {
        return Err(E::source_changed());
    }
    directory.revalidate_same_object()?;
    authority.revalidate_same_object()?;
    Ok(())
}

fn check_membership_path<E: JsonlFamilyError>(path: &Path) -> JsonlResult<(), E> {
    if path.as_os_str().as_encoded_bytes().len() > PROVIDER_JSONL_INVENTORY_MAX_PATH_BYTES {
        return Err(E::invalid_payload(
            "JSONL membership path exceeds the provider inventory bound".to_owned(),
        ));
    }
    Ok(())
}
