//! The website's fingerprint facets for one normalized tx.
//!
//! A facet is one tx property, such as its sequence or locktime shape, and the
//! website groups txs into fingerprints by their values across all facets.
//!
//! Applies the `facets` rules of `etl/fingerprints.sql` to a single row, so a
//! change to either must be made in both.

use serde::Serialize;

use super::normalize::{NormalizedTx, schema_ref};

/// A fingerprint's key: its facets joined with `|`, e.g. `2|rbf|none|ALL|p2wpkh|true|none|single|false`.
pub type State = String;

/// One tx's value for each facet of `fingerprints.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Facets {
    pub version: String,
    pub seq: String,
    pub lock: String,
    pub sighash: String,
    pub family: String,
    pub lowr: String,
    pub data: String,
    pub input_order: String,
    pub output_order: String,
}

impl Facets {
    /// This tx's [`State`].
    pub fn state(&self) -> State {
        [
            &self.version,
            &self.seq,
            &self.lock,
            &self.sighash,
            &self.family,
            &self.lowr,
            &self.data,
            &self.input_order,
            &self.output_order,
        ]
        .map(String::as_str)
        .join("|")
    }
}

/// Facets of `norm`, which must be encoded against [`schema_ref`].
pub fn facets(norm: &NormalizedTx) -> Facets {
    let columns = &schema_ref().columns;
    let set: Vec<&str> = columns
        .iter()
        .zip(&norm.x)
        .filter(|(_, v)| **v != 0.0)
        .map(|(c, _)| c.as_str())
        .collect();
    let on = |name: &str| set.contains(&name);
    let value = |name: &str| {
        let i = columns.iter().position(|c| c == name);
        norm.x[i.unwrap_or_else(|| panic!("{name} missing from schema"))]
    };
    let prefixed = |prefix: &str| {
        let prefix = format!("{prefix}__");
        set.iter()
            .filter(|c| c.starts_with(&prefix))
            .map(|c| suffix(c))
            .collect::<Vec<_>>()
    };

    let mut data: Vec<&str> = prefixed("output_type")
        .into_iter()
        .filter(|s| s.starts_with("op_return") || *s == "p2ms" || *s == "unknown")
        .collect();
    data.extend(
        ["reveals_inscription", "fp_any_taproot_annex"]
            .into_iter()
            .filter(|c| on(c)),
    );

    Facets {
        version: (value("fp_version") as i64).to_string(),
        seq: join(prefixed("fp_sequence_shape")),
        lock: join(prefixed("h_locktime_shape")),
        sighash: join(prefixed("h_sighash")),
        family: join(prefixed("input_type")),
        lowr: on("fp_any_low_r_grinding").to_string(),
        data: join(data),
        input_order: join(prefixed("fp_input_order")),
        output_order: on("fp_outputs_bip69_sorted").to_string(),
    }
}

/// What follows the last `__`, or the whole name, like the SQL's `regexp_replace(name, '^.*__', '')`.
fn suffix(column: &str) -> &str {
    column.rsplit_once("__").map_or(column, |(_, s)| s)
}

fn join(labels: Vec<&str>) -> String {
    if labels.is_empty() {
        "none".into()
    } else {
        labels.join("+")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A row with `fp_version` 2 and exactly the named columns true.
    fn with(names: &[&str]) -> NormalizedTx {
        let columns = &schema_ref().columns;
        for n in names {
            assert!(columns.iter().any(|c| c == n), "{n} not in schema");
        }
        let x = columns
            .iter()
            .map(|c| match c.as_str() {
                "fp_version" => 2.0,
                c if names.contains(&c) => 1.0,
                _ => 0.0,
            })
            .collect();
        NormalizedTx { block_height: 0, x }
    }

    #[test]
    fn empty_row_is_none_and_false() {
        let f = facets(&with(&[]));
        assert_eq!(f.version, "2");
        for v in [
            &f.seq,
            &f.lock,
            &f.sighash,
            &f.family,
            &f.data,
            &f.input_order,
        ] {
            assert_eq!(v, "none");
        }
        assert_eq!(f.lowr, "false");
        assert_eq!(f.output_order, "false");
        assert_eq!(f.state(), "2|none|none|none|none|false|none|none|false");
    }

    #[test]
    fn sets_join_in_column_order() {
        let f = facets(&with(&[
            "h_sighash__ALL|ANYONECANPAY",
            "h_sighash__ALL",
            "input_type__p2wpkh",
            "input_type__p2pkh",
            "fp_any_low_r_grinding",
            "fp_outputs_bip69_sorted",
        ]));
        assert_eq!(f.sighash, "ALL+ALL|ANYONECANPAY");
        assert_eq!(f.family, "p2pkh+p2wpkh");
        assert_eq!(f.lowr, "true");
        assert_eq!(f.output_order, "true");
    }

    /// `data` lists output types first, then the inscription and annex flags,
    /// even though `fp_any_taproot_annex` comes earlier in the schema.
    #[test]
    fn data_keeps_only_data_outputs_in_sql_order() {
        let f = facets(&with(&[
            "fp_any_taproot_annex",
            "reveals_inscription",
            "output_type__p2tr",
            "output_type__op_return_runestone",
            "output_type__p2ms",
        ]));
        assert_eq!(
            f.data,
            "p2ms+op_return_runestone+reveals_inscription+fp_any_taproot_annex"
        );
    }
}
