//! What the methods of `Option`, `Vec`, `Mutex`, iterators and their like
//! return, as far as the type inside them goes.

use super::resolver::Entity;

/// Which wrapper a value is in; see `parser::rust_scope` for the notation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wrapper {
    /// `[`: `Option`, `Result`, collections, locks, iterators.
    One,
    /// `{`: a map, by its values.
    Map,
    /// `~`: a lock guard or extractor, which also answers as its content.
    Guard,
    /// `(key, value)` or `(index, value)`.
    Pair,
}

fn wrapped(with: Wrapper, inner: &Entity) -> Entity {
    Entity::Wrapped(with, Box::new(inner.clone()))
}

/// The value of `.name()` (or of the operator `name`) on a wrapper around
/// `inner`. `None` when the content answers instead.
pub fn on_wrapper(with: Wrapper, inner: &Entity, name: &str) -> Option<Entity> {
    use Wrapper::*;
    Some(match (with, name) {
        (One, "*" | "#" | "unwrap" | "expect" | "unwrap_or" | "unwrap_or_default" | "unwrap_or_else"
            | "unwrap_unchecked" | "into_inner" | "borrow" | "borrow_mut" | "swap_remove" | "get_or_insert_with"
            | "get_or_insert" | "get_or_init" | "load_full" | "sum" | "is_some_and") => inner.clone(),
        (One, "lock" | "read" | "write" | "blocking_lock" | "blocking_read" | "blocking_write" | "load") => wrapped(Guard, inner),
        (One, "try_lock" | "try_read" | "try_write" | "try_borrow" | "try_borrow_mut") => wrapped(One, inner),
        (One, "enumerate") => wrapped(One, &wrapped(Pair, inner)),
        (One, "flatten" | "concat") => match inner {
            Entity::Wrapped(One, _) => inner.clone(),
            _ => Entity::Unknown,
        },
        (One, "iter" | "iter_mut" | "into_iter" | "drain" | "filter" | "rev" | "skip" | "take" | "cloned" | "copied"
            | "chain" | "peekable" | "as_ref" | "as_mut" | "as_deref" | "as_deref_mut" | "as_slice" | "as_mut_slice"
            | "clone" | "to_vec" | "to_owned" | "collect" | "ok" | "ok_or" | "ok_or_else" | "or" | "or_else" | "map_err"
            | "context" | "with_context" | "wrap_err" | "inspect_err" | "inspect" | "first" | "last" | "first_mut" | "last_mut"
            | "get" | "get_mut" | "next" | "next_back" | "peek" | "peek_mut" | "pop" | "pop_front" | "pop_back" | "front"
            | "back" | "front_mut" | "back_mut" | "find" | "max" | "min" | "max_by" | "min_by" | "max_by_key"
            | "min_by_key" | "nth" | "replace" | "cycle" | "step_by" | "skip_while" | "take_while" | "by_ref"
            | "split_off" | "reduce" | "recv" | "try_recv" | "blocking_recv" | "recv_timeout" | "upgrade" | "downgrade"
            | "sorted" | "sorted_by" | "sorted_by_key" | "fuse" | "values" | "union" | "intersection" | "difference"
            | "into_boxed_slice" | "par_iter" | "into_par_iter" | "try_iter" | "extract_if") => wrapped(One, inner),
        (One, "chunks" | "windows" | "split" | "chunks_exact" | "chunk_by") => wrapped(One, &wrapped(One, inner)),
        (One, "into_parts") => Entity::Unknown,
        (One, _) => Entity::Unknown,

        (Map, "*") => wrapped(Pair, inner),
        (Map, "#" | "or_insert" | "or_insert_with" | "or_default" | "or_insert_with_key") => inner.clone(),
        (Map, "entry" | "and_modify" | "clone" | "as_ref" | "as_mut" | "to_owned") => wrapped(Map, inner),
        (Map, "get" | "get_mut" | "remove" | "insert" | "values" | "values_mut" | "into_values") => wrapped(One, inner),
        (Map, "iter" | "iter_mut" | "into_iter" | "drain" | "range" | "first_key_value" | "last_key_value"
            | "pop_first" | "pop_last" | "get_key_value" | "remove_entry") => wrapped(One, &wrapped(Pair, inner)),
        (Map, "keys" | "into_keys") => wrapped(One, &Entity::Unknown),
        (Map, _) => Entity::Unknown,

        (Pair, "1") => inner.clone(),
        (Pair, "clone") => wrapped(Pair, inner),
        (Pair, _) => Entity::Unknown,

        (Guard, "*" | "unwrap" | "expect" | "unwrap_or_else" | "0" | "into_inner") => inner.clone(),
        (Guard, "map_err" | "context" | "ok") => wrapped(Guard, inner),
        (Guard, _) => return None,
    })
}

/// Methods most types get from a derive or a blanket impl and that return the
/// type itself.
pub fn returns_self(name: &str) -> bool {
    matches!(name, "clone" | "default" | "to_owned" | "borrow" | "borrow_mut" | "as_ref" | "as_mut" | "deref"
        | "deref_mut" | "by_ref" | "into_iter" | "max" | "min" | "clamp" | "boxed" | "cloned" | "unwrap")
}
