//! Prepare instrumentation is inert outside trial builds.
#[cfg(feature = "hub-trials")]
mod active;
#[cfg(feature = "hub-trials")]
pub(crate) use active::Detail;
#[cfg(not(feature = "hub-trials"))]
pub(crate) use inactive::Detail;

#[derive(Default, serde::Serialize)]
pub(crate) struct Counts {
    calls: u64,
    ns: u64,
    commit_reads: u64,
    node_reads: u64,
    blob_reads: u64,
    rewrite_reads: u64,
    decision_reads: u64,
    candidate_reads: u64,
    other_reads: u64,
    pub rows: usize,
    pub authorized: usize,
    pub dependencies: usize,
    pub waiting: usize,
    pub deferred: usize,
    pub included: usize,
    pub fast_forward: usize,
    pub already_included: usize,
    pub no_base: usize,
    pub ancestry_hits: usize,
    pub capacity_clears: usize,
    pub epoch_clears: usize,
    pub visited: usize,
    pub graph_walks: usize,
    pub graph_visited: usize,
    pub intent_hits: usize,
    pub intent_misses: usize,
    pub metadata_hits: usize,
    pub index_hits: usize,
    pub index_misses: usize,
    pub group_hits: usize,
    pub group_misses: usize,
    pub missing_object: usize,
    pub reuse_denied: usize,
    pub reused: usize,
    pub pending: usize,
}

#[cfg(not(feature = "hub-trials"))]
mod inactive {
    use super::Counts;

    #[derive(Default)]
    pub(crate) struct Detail;

    pub(crate) struct Scope;

    // Keep explicit phase boundaries valid even when there is nothing to time.
    impl Drop for Scope {
        fn drop(&mut self) {}
    }

    impl Detail {
        #[inline]
        pub(crate) fn phase(&self, _: &'static str) -> Scope {
            Scope
        }

        #[inline]
        pub(crate) fn count(&self, _: impl FnOnce(&mut Counts)) {}

        #[inline]
        pub(crate) fn read(&self, _: &str) {}
    }

    #[test]
    fn scopes_are_zero_sized_and_skip_updates() {
        assert_eq!(size_of::<Detail>(), 0);
        assert_eq!(size_of::<Scope>(), 0);
        let scope = Detail.phase("tickets");
        Detail.read(crate::store::COMMIT);
        Detail.count(|_| panic!("inactive counters must not run"));
        drop(scope);
    }
}
