//! The list of aggregate functions.

/// What an aggregate computes. A new one is added here; the compiler then asks
/// for its accumulator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AggKind {
    Count,
    Sum,
    Min,
    Max,
    Avg,
    Median,
    /// `max_by` when `max`, else `min_by`; takes a value and a key.
    Extreme {
        max: bool,
    },
    AnyValue,
    Mode,
    /// `percentile_cont(p) WITHIN GROUP (ORDER BY x)`.
    /// With `disc`, `percentile_disc`: a value of the input, not interpolated.
    Percentile {
        disc: bool,
    },
    /// `count_if(condition)`.
    CountIf,
    /// `group_concat` / `string_agg`.
    Concat,
    /// `array_agg` and its JSON spellings.
    Array,
    /// Takes a key and a value.
    Object,
    Spread {
        sample: bool,
        sqrt: bool,
    },
    /// `bool_and` when `all`, else `bool_or`.
    Bool {
        all: bool,
    },
}

impl AggKind {
    /// The aggregate called `name` (lowercase).
    pub(super) fn from_name(name: &str) -> Option<Self> {
        let spread = |sample, sqrt| Self::Spread { sample, sqrt };

        Some(match name {
            "count" => Self::Count,
            "sum" => Self::Sum,
            "min" => Self::Min,
            "max" => Self::Max,
            "avg" => Self::Avg,
            "median" => Self::Median,
            "max_by" | "arg_max" => Self::Extreme { max: true },
            "min_by" | "arg_min" => Self::Extreme { max: false },
            "any_value" => Self::AnyValue,
            "mode" => Self::Mode,
            "percentile_cont" => Self::Percentile { disc: false },
            "percentile_disc" => Self::Percentile { disc: true },
            "count_if" => Self::CountIf,
            "group_concat" | "string_agg" | "listagg" => Self::Concat,
            "array_agg" | "json_agg" | "json_group_array" => Self::Array,
            "json_object_agg" | "json_group_object" => Self::Object,
            "stddev" | "stddev_samp" => spread(true, true),
            "stddev_pop" => spread(false, true),
            "variance" | "var_samp" => spread(true, false),
            "var_pop" => spread(false, false),
            "bool_and" | "every" => Self::Bool { all: true },
            "bool_or" => Self::Bool { all: false },
            _ => return None,
        })
    }

    /// Whether it accepts `OVER`.
    pub(super) fn takes_window(self) -> bool {
        !matches!(self, Self::Percentile { .. })
    }

    /// Whether its result is new text, rather than a number or one of its inputs.
    pub(super) fn builds_text(self) -> bool {
        matches!(self, Self::Concat | Self::Array | Self::Object)
    }

    /// Whether it reads one argument, so that a second would be ignored.
    pub(super) fn takes_one_argument(self) -> bool {
        !matches!(self, Self::Object | Self::Extreme { .. } | Self::Concat)
    }

    /// Whether the order of the input changes the result, so `ORDER BY` is allowed.
    pub(super) fn takes_order_by(self) -> bool {
        matches!(self, Self::Concat | Self::Array | Self::Object)
    }
}
