pub use ctx_history_index_format::clear_manifest_cache_for_root;
pub use ctx_history_index_generation::{
    read_metrics, AtomicPublicationStage, AtomicReplacementFailureProbe, PublicationIoProbe,
    PublicationIoProbeGuard,
};
pub use ctx_history_index_query::{core_record_decodes, reset_core_record_decodes};

use super::IndexError;

pub fn publication_io_error(error: &IndexError) -> Option<&std::io::Error> {
    match error {
        IndexError::Io(error) => Some(error),
        IndexError::Tantivy(tantivy::TantivyError::IoError(error)) => Some(error),
        _ => None,
    }
}
