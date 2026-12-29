//! Bounded, evenly sampled plot of the complete immutable Arrow result.

use std::collections::{BTreeMap, HashSet};

use nsh_base::checkbox;
use nsh_base::plot::{Curve, grid, line, plot};
use nsh_core::element::{RowAccessor, Rows};
use nsh_core::prelude::*;
use omo_protocol::{result_ref::ResultRef, series::ZarrResultDetails};

use crate::host::ipc_pages::{IpcPageReader, MAX_PLOT_POINTS, MAX_PLOT_SERIES};

#[derive(Clone, PartialEq)]
pub(super) struct PlotInput {
    pub reference: ResultRef,
    pub source_rows: u64,
    pub worker_sampled: bool,
    pub zarr: Option<ZarrResultDetails>,
    pub run_reference_time_utc: Option<String>,
}

#[derive(Clone, PartialEq)]
struct PlotDimension {
    unit: String,
    rows: Rows,
}

struct PlotDimensionSample {
    unit: String,
    sampled_rows: usize,
    columns: Vec<(String, Vec<f64>)>,
}

struct PlotSample {
    sampled_rows: usize,
    missing_values: usize,
    dimensions: Vec<PlotDimensionSample>,
}

fn group_plot_columns(columns: Vec<(String, String, Vec<f64>)>) -> Vec<PlotDimensionSample> {
    let mut by_unit = BTreeMap::<String, Vec<(String, Vec<f64>)>>::new();
    for (unit, name, values) in columns {
        by_unit.entry(unit).or_default().push((name, values));
    }

    by_unit
        .into_iter()
        .map(|(unit, mut columns)| {
            let sampled_rows = columns
                .iter()
                .map(|(_, values)| values.len())
                .max()
                .unwrap_or(0);
            for (_, values) in &mut columns {
                values.resize(sampled_rows, f64::NAN);
            }
            PlotDimensionSample {
                unit,
                sampled_rows,
                columns,
            }
        })
        .collect()
}

fn numeric_plot_sample(sample: crate::host::ipc_pages::NumericSample) -> PlotSample {
    let missing_values = sample
        .columns
        .iter()
        .map(|(_, values)| values.iter().filter(|value| !value.is_finite()).count())
        .sum();
    let sampled_rows = sample.sampled_rows;
    PlotSample {
        sampled_rows,
        missing_values,
        dimensions: vec![PlotDimensionSample {
            unit: "Unit unspecified".into(),
            sampled_rows,
            columns: sample.columns,
        }],
    }
}

fn format_plot_data_state(missing_values: usize, reference: &ResultRef, sampled: bool) -> String {
    let mut notes = Vec::with_capacity(3);
    if missing_values > 0 {
        notes.push(format!("MISSING in sample: {missing_values}"));
    }
    if reference.truncated {
        notes.push(format!(
            "TRUNCATED at {} rows / {} B",
            reference.limits.rows, reference.limits.bytes
        ));
    }
    if sampled {
        notes.push("PLOT SAMPLED (table result remains complete)".into());
    }
    if notes.is_empty() {
        String::new()
    } else {
        format!("; {}", notes.join("; "))
    }
}
const SERIES_COLORS: [u32; MAX_PLOT_SERIES] = [
    0x286354, 0xbd7950, 0x5479a3, 0x9b5e78, 0x65843d, 0xb05243, 0x6f5aa8, 0x9c7f32, 0x3a8d8b,
    0xc45c8a, 0x698d54, 0x8a6d59, 0x4a6e8e, 0xa16c9c, 0x7a842d, 0x4b8270, 0xad6544, 0x6c6c9e,
    0x8b824b, 0x547e9e,
];

fn format_zarr_provenance(
    zarr: &ZarrResultDetails,
    run_reference_time_utc: Option<&str>,
) -> String {
    let run_time = run_reference_time_utc.unwrap_or("unknown");
    let run_ref = zarr
        .run_ref
        .as_ref()
        .map(|run| run.0.as_str())
        .unwrap_or("unknown");
    let metrics = zarr
        .metric_units
        .iter()
        .map(|unit| {
            let conversion = unit
                .conversion
                .as_ref()
                .map(|value| format!("; conversion: {value}"))
                .unwrap_or_default();
            format!(
                "{}: {} → {}{conversion}",
                unit.array_name, unit.source_unit, unit.display_unit
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    let skipped = if zarr.skipped.is_empty() {
        String::new()
    } else {
        format!("; skipped: {}", zarr.skipped.join(", "))
    };
    let manifest = zarr.manifest_id.as_deref().unwrap_or("unknown");
    format!(
        " · run initialization UTC {run_time} · run {run_ref} · manifest {manifest}; metrics: {metrics}{skipped}"
    )
}

fn zarr_metric_label(
    metric: &omo_protocol::zarr::ZarrMetric,
    unit: Option<&omo_protocol::series::ZarrMetricUnit>,
) -> String {
    let statistic = metric.statistic.as_str();
    let unit_label = unit
        .filter(|unit| !unit.source_unit.is_empty())
        .map(|unit| {
            let displayed = if unit.source_unit == unit.display_unit {
                unit.source_unit.clone()
            } else {
                format!("{} → {}", unit.source_unit, unit.display_unit)
            };
            let conversion = unit
                .conversion
                .as_deref()
                .map(|value| format!("; {value}"))
                .unwrap_or_default();
            format!(" ({displayed}{conversion})")
        })
        .unwrap_or_default();
    format!("{} · {statistic}{unit_label}", metric.variable)
}

fn read_zarr_value_sample(
    reader: &IpcPageReader,
    zarr: &ZarrResultDetails,
    max_points: usize,
    max_series: usize,
) -> Result<PlotSample, String> {
    use arrow::array::Array;
    use arrow::util::display::array_value_to_string;

    let total = reader.total_rows();
    if total == 0 || max_points == 0 || max_series == 0 {
        return Ok(PlotSample {
            sampled_rows: 0,
            missing_values: 0,
            dimensions: Vec::new(),
        });
    }

    let units = zarr
        .metric_units
        .iter()
        .map(|unit| (unit.array_name.as_str(), unit))
        .collect::<std::collections::HashMap<_, _>>();
    let labels = zarr
        .metrics
        .iter()
        .map(|metric| {
            let unit = units.get(metric.array_name.as_str()).copied();
            (metric.array_name.as_str(), zarr_metric_label(metric, unit))
        })
        .collect::<std::collections::HashMap<_, _>>();
    let page_size = max_points.saturating_mul(16).clamp(256, 16_384) as u64;
    let mut start = 0;
    let mut missing_values = 0usize;
    let mut groups = BTreeMap::<(String, String), Vec<f64>>::new();
    while start < total {
        let page_rows = (total - start).min(page_size);
        let page = reader
            .read_rows(start, page_rows)
            .map_err(|error| error.to_string())?;
        if page.rows == 0 {
            break;
        }
        for batch in &page.batches {
            let schema = batch.schema();
            let Some(value_index) = schema.index_of("value").ok() else {
                continue;
            };
            let station_index = schema.index_of("station_id").ok();
            let variable_index = schema.index_of("variable").ok();
            let value_array = batch.column(value_index);
            for row in 0..batch.num_rows() {
                let station = station_index
                    .and_then(|index| array_value_to_string(batch.column(index).as_ref(), row).ok())
                    .unwrap_or_else(|| "unknown".into());
                let variable = variable_index
                    .and_then(|index| array_value_to_string(batch.column(index).as_ref(), row).ok())
                    .unwrap_or_else(|| "value".into());
                let label = labels
                    .get(variable.as_str())
                    .map(String::as_str)
                    .unwrap_or(variable.as_str());
                let unit = units
                    .get(variable.as_str())
                    .map(|unit| unit.source_unit.as_str())
                    .filter(|unit| !unit.is_empty())
                    .unwrap_or("Unit unspecified")
                    .to_owned();
                let key = (unit, format!("{station} · {label}"));
                if !groups.contains_key(&key) && groups.len() >= max_series {
                    continue;
                }
                let values = groups.entry(key).or_default();
                if values.len() < max_points {
                    let value = if value_array.is_null(row) {
                        missing_values = missing_values.saturating_add(1);
                        f64::NAN
                    } else {
                        match array_value_to_string(value_array.as_ref(), row)
                            .ok()
                            .and_then(|value| value.parse().ok())
                        {
                            Some(value) => value,
                            None => {
                                missing_values = missing_values.saturating_add(1);
                                f64::NAN
                            }
                        }
                    };
                    values.push(value);
                }
            }
        }
        start = start.saturating_add(page.rows);
        if groups.len() == max_series && groups.values().all(|values| values.len() >= max_points) {
            break;
        }
    }
    let dimensions = group_plot_columns(
        groups
            .into_iter()
            .map(|((unit, name), values)| (unit, name, values))
            .collect(),
    );
    let sampled_rows = dimensions
        .iter()
        .map(|dimension| dimension.sampled_rows)
        .max()
        .unwrap_or(0);
    Ok(PlotSample {
        sampled_rows,
        missing_values,
        dimensions,
    })
}

pub(crate) fn panel(
    _rows: Signal<Rows>,
    result: Signal<Option<ResultRef>>,
    plot_input: Signal<Option<PlotInput>>,
) -> impl IntoElement {
    let status = signal(String::from("No result is available yet."));
    let sample_count = signal(0usize);
    let dimensions = signal(Vec::<PlotDimension>::new());
    let series_count = computed(move || {
        dimensions
            .get()
            .iter()
            .map(|dimension| dimension.rows.keys().count())
            .sum::<usize>()
    });
    let request_ticket = signal(0u64);
    let hidden = signal(HashSet::<String>::new());

    effect(move || {
        let input = plot_input.get().or_else(|| {
            result
                .get()
                .filter(|reference| reference.id == "fixture-result")
                .map(|reference| PlotInput {
                    source_rows: reference.rows,
                    reference,
                    worker_sampled: false,
                    zarr: None,
                    run_reference_time_utc: None,
                })
        });
        match input {
            Some(input) => {
                let reference = input.reference;
                let ticket = request_ticket.get_untracked().saturating_add(1);
                request_ticket.set(ticket);
                hidden.set(HashSet::new());
                dimensions.set(Vec::new());
                sample_count.set(0);
                status.set(format!(
                    "Sampling up to {MAX_PLOT_POINTS} points per numeric series…"
                ));

                let path = reference.path.clone();
                let expected_id = reference.id.clone();
                let expected_generation = reference.generation;
                let identity_reference = reference.clone();
                let source_rows = input.source_rows;
                let worker_sampled = input.worker_sampled;
                let zarr = input.zarr.clone();
                let run_reference_time_utc = input.run_reference_time_utc.clone();
                let current_result = result;
                let current_plot_input = plot_input;
                let current_ticket = request_ticket;
                let dimensions_signal = dimensions;
                let count_signal = sample_count;
                let status_signal = status;
                spawn(async move {
                    let zarr_details = zarr.clone();
                    let sampled = blocking(move || {
                        let reader =
                            IpcPageReader::open(path).map_err(|error| error.to_string())?;
                        if let Some(details) = zarr_details.as_ref() {
                            read_zarr_value_sample(
                                &reader,
                                details,
                                MAX_PLOT_POINTS,
                                MAX_PLOT_SERIES,
                            )
                        } else {
                            reader
                                .read_numeric_sample(MAX_PLOT_POINTS, MAX_PLOT_SERIES)
                                .map(numeric_plot_sample)
                                .map_err(|error| error.to_string())
                        }
                    })
                    .await;

                    if current_ticket.get_untracked() != ticket {
                        return;
                    }
                    let still_current = if worker_sampled {
                        current_plot_input.get_untracked().is_some_and(|current| {
                            current.reference.id == expected_id
                                && current.reference.generation == expected_generation
                                && current.reference.path == identity_reference.path
                        })
                    } else {
                        current_result.get_untracked().is_some_and(|current| {
                            current.id == expected_id && current.generation == expected_generation
                        })
                    };
                    if !still_current {
                        return;
                    }

                    match sampled {
                        Ok(Ok(sample)) => {
                            let sampled_rows = sample.sampled_rows;
                            let series_count = sample
                                .dimensions
                                .iter()
                                .map(|dimension| dimension.columns.len())
                                .sum::<usize>();
                            let data_state = format_plot_data_state(
                                sample.missing_values,
                                &reference,
                                (sample.sampled_rows as u64) < source_rows,
                            );
                            let axis_count = sample.dimensions.len();
                            count_signal.set(sampled_rows);
                            dimensions_signal.set(
                                sample
                                    .dimensions
                                    .into_iter()
                                    .map(|dimension| PlotDimension {
                                        unit: dimension.unit,
                                        rows: Rows::from_columns(
                                            dimension.sampled_rows,
                                            dimension
                                                .columns
                                                .into_iter()
                                                .map(|(name, values)| (name.into(), values)),
                                        ),
                                    })
                                    .collect(),
                            );
                            let provenance = zarr
                                .as_ref()
                                .map(|details| {
                                    format_zarr_provenance(
                                        details,
                                        run_reference_time_utc.as_deref(),
                                    )
                                })
                                .unwrap_or_default();
                            let status = if zarr.is_some() {
                                format!(
                                    "Zarr plot: {sampled_rows} lead-time points across {series_count} station/metric series on {axis_count} unit-specific plots; cap: {MAX_PLOT_SERIES} series × {MAX_PLOT_POINTS} points{data_state}{provenance}"
                                )
                            } else {
                                let downsampled = source_rows > sampled_rows as u64;
                                let label = if downsampled {
                                    if worker_sampled {
                                        "Worker downsampled"
                                    } else {
                                        "Fixture downsampled"
                                    }
                                } else {
                                    "Evenly sampled"
                                };
                                format!(
                                    "{label} {sampled_rows} of {source_rows} result rows across {series_count} numeric series; cap: {MAX_PLOT_SERIES} series × {MAX_PLOT_POINTS} points{data_state}."
                                )
                            };
                            status_signal.set(status);
                        }
                        Ok(Err(error)) => {
                            status_signal.set(format!("Could not sample result for plot: {error}"))
                        }
                        Err(error) => {
                            status_signal.set(format!("Plot sampling task failed: {error}"))
                        }
                    }
                });
            }
            None => {
                request_ticket.update(|ticket| *ticket = ticket.saturating_add(1));
                dimensions.set(Vec::new());
                sample_count.set(0);
                status.set(if result.get_untracked().is_some() {
                    "This result has no numeric columns for plotting.".into()
                } else {
                    "No result is available yet.".into()
                });
            }
        }
    });

    view()
        .app_class("flex-col size-full bg-[#fbfaf6] text-[#24312c] dark:bg-[#171c19] dark:text-[#e6e9e2]")
        .child(
            view()
                .app_class("h-12 shrink-0 flex-row items-center justify-between border-b border-[#e0ddd3] px-4 dark:border-[#343b36]")
                .child(text("PLOT PREVIEW").app_class("text-xs font-semibold tracking-widest text-[#5c6e65] dark:text-[#a6b2a9]"))
                .child(text(move || format!(
                    "{} series · {} sampled points",
                    series_count.get(),
                    sample_count.get()
                )).app_class("text-xs text-[#7d877f] dark:text-[#9ba69e]")),
        )
        .child(
            view()
                .app_class("min-h-0 flex-1 flex-col gap-3 overflow-y-auto p-5")
                .child(text(move || status.get()).app_class("text-xs leading-5 text-[#6b786f] dark:text-[#a4ada6]"))
                .child(each(
                    move || dimensions.get(),
                    |dimension| dimension.unit.clone(),
                    move |dimension, _| {
                        let rows_dimension = dimension;
                        let unit_dimension = dimension;
                        let group_rows = computed(move || rows_dimension.get().rows.clone());
                        let legend = computed(move || {
                            group_rows
                                .get()
                                .keys()
                                .take(MAX_PLOT_SERIES)
                                .enumerate()
                                .map(|(index, key)| (index, key.to_owned()))
                                .collect::<Vec<_>>()
                        });
                        let display_unit = move || unit_dimension.get().unit.clone();
                        let rows_for_series = group_rows;
                        let hidden_for_series = hidden;
                        view()
                            .app_class("flex-col gap-2")
                            .child(
                                text(move || {
                                    let unit = display_unit();
                                    format!("Source-unit scale · {unit}")
                                })
                                .app_class("text-xs font-semibold text-[#52665c] dark:text-[#a6b2a9]"),
                            )
                            .child(
                                plot()
                                    .data(move || group_rows.get())
                                    .accessibility_label("Numeric query result preview")
                                    .cross_line_class("w-px bg-[#bd7950]/50")
                                    .dot_class("size-2 rounded-full border-2 border-[#fbfaf6] bg-[#bd7950] dark:border-[#171c19]")
                                    .w_full()
                                    .h(px(320.0))
                                    .child(grid().stroke_color(rgb(0xe4e1d8)))
                                    .children((0..MAX_PLOT_SERIES).map(|index| {
                                        let rows_for_series = rows_for_series;
                                        let hidden_for_series = hidden_for_series;
                                        line()
                                            .y(move || {
                                                let keys = rows_for_series
                                                    .get()
                                                    .keys()
                                                    .map(str::to_owned)
                                                    .collect::<Vec<_>>();
                                                let hidden_keys = hidden_for_series.get();
                                                let key = keys
                                                    .get(index)
                                                    .filter(|key| {
                                                        !hidden_keys.contains(key.as_str())
                                                    })
                                                    .cloned()
                                                    .unwrap_or_else(|| {
                                                        let mut missing = format!(
                                                            "__omobench_missing_series_{index}"
                                                        );
                                                        while keys.contains(&missing) {
                                                            missing.push('_');
                                                        }
                                                        missing
                                                    });
                                                Some(RowAccessor::key(key))
                                            })
                                            .curve(Curve::Linear)
                                            .stroke_color(rgb(SERIES_COLORS[index]))
                                            .stroke_width(px(1.6))
                                    })),
                            )
                            .child(
                                view()
                                    .app_class("max-h-[120px] flex-row flex-wrap gap-x-4 gap-y-1")
                                    .child(each(
                                        move || legend.get(),
                                        |(index, key)| (*index, key.clone()),
                                        move |item, _| {
                                            let key = move || item.get().1;
                                            let color = move || {
                                                SERIES_COLORS[item.get().0 % MAX_PLOT_SERIES]
                                            };
                                            checkbox()
                                                .app_class("flex-row items-center gap-2 text-xs")
                                                .indicator_class("size-4 shrink-0 rounded border border-[#a9b3ac] checked:border-[#24584c] checked:bg-[#24584c]")
                                                .checked(move || {
                                                    !hidden_for_series.get().contains(&key())
                                                })
                                                .on_change(move |on: &bool| {
                                                    let name = item.get_untracked().1;
                                                    hidden_for_series.update(|set| {
                                                        if *on {
                                                            set.remove(&name);
                                                        } else {
                                                            set.insert(name);
                                                        }
                                                    });
                                                })
                                                .child(
                                                    view()
                                                        .app_class("size-3 shrink-0 rounded-sm")
                                                        .bg(move || rgb(color())),
                                                )
                                                .child(text(move || key()))
                                        },
                                    )),
                            )
                    },
                ))
                .child(text(move || {
                    if series_count.get() == 0 {
                        "No numeric columns are present in this result.".to_owned()
                    } else {
                        format!(
                            "{} series on {} unit-specific plots (cap {MAX_PLOT_SERIES} series × {MAX_PLOT_POINTS} points).",
                            series_count.get(),
                            dimensions.get().len()
                        )
                    }
                }).app_class("text-xs text-[#77837b] dark:text-[#9ba69e]")),
        )
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use omo_protocol::result_ref::{ResultLimits, ResultRef};

    use super::{format_plot_data_state, group_plot_columns};

    #[test]
    fn plot_groups_keep_source_units_on_independent_axes() {
        let dimensions = group_plot_columns(vec![
            ("K".into(), "S1 · temperature · mean".into(), vec![1.0, 2.0]),
            ("m/s".into(), "S1 · wind · mean".into(), vec![3.0]),
            ("K".into(), "S2 · temperature · mean".into(), vec![4.0, 5.0]),
        ]);

        assert_eq!(
            dimensions
                .iter()
                .map(|dimension| dimension.unit.as_str())
                .collect::<Vec<_>>(),
            vec!["K", "m/s"]
        );
        assert_eq!(dimensions[0].columns.len(), 2);
        assert_eq!(dimensions[1].columns.len(), 1);
    }

    #[test]
    fn zarr_plot_labels_preserve_source_unit_conversion_and_statistic() {
        use omo_protocol::series::ZarrMetricUnit;
        use omo_protocol::zarr::{ZarrGroup, ZarrMetric, ZarrStatistic};

        let metric = ZarrMetric {
            group: ZarrGroup::Res0p1,
            array_name: "temperature_2m_mean".into(),
            variable: "temperature_2m".into(),
            statistic: ZarrStatistic::P90,
        };
        let unit = ZarrMetricUnit {
            array_name: "temperature_2m_mean".into(),
            source_unit: "K".into(),
            display_unit: "°C".into(),
            conversion: Some("K_to_C".into()),
        };

        assert_eq!(
            super::zarr_metric_label(&metric, Some(&unit)),
            "temperature_2m · p90 (K → °C; K_to_C)"
        );
    }

    #[test]
    fn plot_state_distinguishes_missing_and_truncated_data() {
        let reference = ResultRef {
            id: "r1".into(),
            generation: 1,
            path: PathBuf::from("/tmp/r1.arrow"),
            rows: 100,
            schema_hash: "0".repeat(64),
            truncated: true,
            limits: ResultLimits {
                rows: 100,
                bytes: 1_000,
            },
        };

        let state = format_plot_data_state(2, &reference, false);
        assert!(state.contains("MISSING in sample: 2"));
        assert!(state.contains("TRUNCATED at 100 rows / 1000 B"));
    }
}
