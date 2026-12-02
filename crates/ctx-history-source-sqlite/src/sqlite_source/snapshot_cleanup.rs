use super::*;

pub(super) fn close_snapshot_read_connection(
    connection: Connection,
    artifact: SqliteArtifactKind,
) -> SqliteSourceAccessResult<()> {
    let clear = clear_snapshot_authorizer(&connection).map_err(|source| {
        SqliteSourceAccessError::CleanupUnavailable {
            operation: "clearing the SQLite snapshot authorizer",
            source: Box::new(source),
        }
        .with_diagnostic(
            SqliteFailurePhase::Cleanup,
            artifact,
            0,
            0,
            SqliteCleanupStatus::Failed,
        )
    });
    let rollback = connection.execute_batch("ROLLBACK").map_err(|source| {
        SqliteSourceAccessError::ScratchSqliteUnavailable {
            operation: "ending the private SQLite read snapshot",
            source,
        }
        .with_diagnostic(
            SqliteFailurePhase::Cleanup,
            artifact,
            0,
            0,
            SqliteCleanupStatus::Failed,
        )
    });
    let close = snapshot::close_private_sqlite_connection(
        connection,
        "closing the private SQLite read snapshot",
        artifact,
        0,
        0,
    );
    let result = combine_sqlite_source_cleanup(clear, rollback);
    combine_sqlite_source_cleanup(result, close)
}

pub(super) fn revalidate_live_database_schema(
    family: &SqliteSourceFamily,
    native_evidence: &SqliteFamilyEvidence,
    expected_schema: &SqliteSchemaEvidence,
) -> SqliteSourceAccessResult<()> {
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (family, native_evidence, expected_schema);
        Err(SqliteSourceAccessError::SnapshotUnavailable {
            reason: "pinned read-only WAL snapshots require the Linux unix VFS".to_owned(),
        })
    }
    #[cfg(target_os = "linux")]
    {
        family.revalidate_database_identity(native_evidence)?;
        let (connection, _authority_handle) =
            snapshot::acquisition::open_pinned_read_only_wal(family)
                .map_err(map_revalidation_error)?;
        let validation = (|| {
            verify_connection_read_only(&connection)?;
            configure_and_pin_snapshot(&connection)?;
            let current = capture_sqlite_evidence(&connection)?;
            if current.schema() != expected_schema {
                return Err(SqliteSourceAccessError::SourceChanged);
            }
            family.revalidate_database_identity_retained(native_evidence)
        })();
        let cleanup =
            close_snapshot_read_connection(connection, SqliteArtifactKind::ProviderDatabase);
        combine_sqlite_source_cleanup(validation, cleanup).map_err(map_revalidation_error)
    }
}

pub(super) fn combine_sqlite_source_cleanup(
    primary: SqliteSourceAccessResult<()>,
    cleanup: SqliteSourceAccessResult<()>,
) -> SqliteSourceAccessResult<()> {
    match (primary, cleanup) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(primary), Ok(())) => Err(primary),
        (Ok(()), Err(cleanup)) => Err(cleanup),
        (Err(primary), Err(cleanup)) => Err(SqliteSourceAccessError::Finalization {
            primary: Box::new(primary),
            cleanup: Box::new(cleanup),
        }),
    }
}
