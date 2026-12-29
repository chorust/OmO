//! Checked, sparse planning for station-oriented Zarr reads.
use super::stations::{StationMatch, StationMatchResult};
use std::collections::{BTreeMap, HashMap};

/// Array geometry and the dimensions used by a station-series selection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArrayLayout {
    pub array_name: String,
    pub shape: Vec<u64>,
    /// Outer chunk (shard) shape.
    pub shard_shape: Vec<u64>,
    /// Encoded inner chunk shape within each shard.
    pub inner_shape: Vec<u64>,
    pub init_axis: usize,
    pub lead_axis: usize,
    pub latitude_axis: usize,
    pub longitude_axis: usize,
    pub init_index: u64,
    /// Decoded bytes per element, used for conservative working-set accounting.
    pub element_bytes: usize,
}

/// One requested metric. Each metric may have a different layout and dimension order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MetricArray(pub ArrayLayout);

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ChunkKey {
    pub array_name: String,
    /// Shard coordinates in array-dimension order.
    pub shard: Vec<u64>,
    /// Inner-chunk coordinates in array-dimension order.
    pub inner: Vec<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InnerChunk {
    pub key: ChunkKey,
    /// Actual decoded extent, clipped at the array edge.
    pub extent: Vec<u64>,
    /// Conservative decoded bytes for this inner chunk.
    pub decoded_bytes: usize,
}

/// A requested result position and its location in the deduplicated chunk list.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Scatter {
    pub station_index: usize,
    pub metric_index: usize,
    pub lead_index: usize,
    pub coordinate_index: u64,
    pub chunk_index: usize,
    /// Row-major element index in the decoded inner chunk's clipped edge extent.
    pub element_index: usize,
}

/// Consecutive inner-chunk ordinals suitable for range coalescing. Runs never cross shards.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChunkRun {
    pub array_name: String,
    pub shard: Vec<u64>,
    pub first_inner_ordinal: u64,
    /// Indices into `Plan::chunks`.
    pub chunk_indices: Vec<usize>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Plan {
    pub rows: usize,
    /// Bytes needed to materialize the requested f64 output rows.
    pub output_bytes: usize,
    /// Sum of unique decoded chunks, output values, and scatter metadata for this batch.
    pub working_set_bytes: usize,
    pub chunks: Vec<InnerChunk>,
    pub scatter: Vec<Scatter>,
    pub runs: Vec<ChunkRun>,
}

/// A request partitioned into independently budgeted plans. Scatter indices refer to the
/// original station slice and lead-index list, so rows can be reconstructed across batches.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PlanBatches {
    pub batches: Vec<Plan>,
    pub rows: usize,
    pub output_bytes: usize,
    pub max_working_set_bytes: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlanError {
    InvalidMetadata,
    Overflow,
    BudgetExceeded,
}

/// Plan matched stations in caller order, then metrics, then the actual lead coordinates in
/// supplied order. Unmatched stations produce no rows. `lead_indices` is the closed window's
/// actual coordinate-index list, not a synthesized range of lead-hour values.
pub fn plan_station_reads(
    stations: &[StationMatch],
    metrics: &[MetricArray],
    lead_indices: &[u64],
    working_set_budget: usize,
) -> Result<Plan, PlanError> {
    if metrics.is_empty() || lead_indices.is_empty() {
        return Err(PlanError::InvalidMetadata);
    }
    let matched = stations
        .iter()
        .enumerate()
        .filter_map(|(index, station)| {
            if let StationMatchResult::Matched {
                latitude_index,
                longitude_index,
                ..
            } = &station.result
            {
                Some((index, *latitude_index, *longitude_index))
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    let rows = matched
        .len()
        .checked_mul(metrics.len())
        .and_then(|v| v.checked_mul(lead_indices.len()))
        .ok_or(PlanError::Overflow)?;
    let output_bytes = rows
        .checked_mul(std::mem::size_of::<f64>())
        .ok_or(PlanError::Overflow)?;
    let scatter_bytes = rows
        .checked_mul(std::mem::size_of::<Scatter>())
        .ok_or(PlanError::Overflow)?;
    let fixed_working_set = output_bytes
        .checked_add(scatter_bytes)
        .ok_or(PlanError::Overflow)?;
    if fixed_working_set > working_set_budget {
        return Err(PlanError::BudgetExceeded);
    }

    for (index, metric) in metrics.iter().enumerate() {
        validate_layout(&metric.0)?;
        if metrics[..index]
            .iter()
            .any(|previous| previous.0.array_name == metric.0.array_name)
        {
            return Err(PlanError::InvalidMetadata);
        }
    }

    let mut chunks = Vec::<InnerChunk>::new();
    let mut chunk_lookup = HashMap::<ChunkKey, usize>::new();
    let mut decoded_bytes = 0_usize;
    let mut scatter = Vec::with_capacity(rows);
    for (station_index, lat, lon) in matched {
        for (metric_index, metric) in metrics.iter().enumerate() {
            let layout = &metric.0;
            for (lead_index, &coordinate_index) in lead_indices.iter().enumerate() {
                let mut indices = vec![0_u64; layout.shape.len()];
                indices[layout.init_axis] = layout.init_index;
                indices[layout.lead_axis] = coordinate_index;
                indices[layout.latitude_axis] = lat as u64;
                indices[layout.longitude_axis] = lon as u64;
                let (key, element_index, extent) = locate(layout, &indices)?;
                let chunk_index = if let Some(&found) = chunk_lookup.get(&key) {
                    found
                } else {
                    let chunk_bytes = product_usize(&extent)?
                        .checked_mul(layout.element_bytes)
                        .ok_or(PlanError::Overflow)?;
                    let next_working_set = decoded_bytes
                        .checked_add(chunk_bytes)
                        .ok_or(PlanError::Overflow)?;
                    if next_working_set
                        .checked_add(fixed_working_set)
                        .ok_or(PlanError::Overflow)?
                        > working_set_budget
                    {
                        return Err(PlanError::BudgetExceeded);
                    }
                    decoded_bytes = next_working_set;
                    let found = chunks.len();
                    chunks.push(InnerChunk {
                        key: key.clone(),
                        extent,
                        decoded_bytes: chunk_bytes,
                    });
                    chunk_lookup.insert(key, found);
                    found
                };
                scatter.push(Scatter {
                    station_index,
                    metric_index,
                    lead_index,
                    coordinate_index,
                    chunk_index,
                    element_index,
                });
            }
        }
    }
    let working_set_bytes = decoded_bytes
        .checked_add(fixed_working_set)
        .ok_or(PlanError::Overflow)?;
    let runs = build_runs(&chunks, metrics)?;
    Ok(Plan {
        rows,
        output_bytes,
        working_set_bytes,
        chunks,
        scatter,
        runs,
    })
}

/// Partition an oversized request first by contiguous lead windows, then by contiguous station
/// subsets when even one lead window cannot fit all stations. An individual station/lead row
/// that exceeds the budget is returned as `BudgetExceeded`; no batch is read by this planner.
pub fn plan_station_read_batches(
    stations: &[StationMatch],
    metrics: &[MetricArray],
    lead_indices: &[u64],
    working_set_budget: usize,
) -> Result<PlanBatches, PlanError> {
    if metrics.is_empty() || lead_indices.is_empty() {
        return Err(PlanError::InvalidMetadata);
    }
    let mut batches = Vec::new();
    let mut lead_start = 0;
    while lead_start < lead_indices.len() {
        let mut low = 1;
        let mut high = lead_indices.len() - lead_start;
        let mut selected: Option<(usize, Vec<Plan>)> = None;
        while low <= high {
            let lead_count = low + (high - low) / 2;
            let lead_end = lead_start + lead_count;
            match partition_stations(
                stations,
                metrics,
                &lead_indices[lead_start..lead_end],
                lead_start,
                working_set_budget,
            ) {
                Ok(candidate) => {
                    selected = Some((lead_end, candidate));
                    low = lead_count + 1;
                }
                Err(PlanError::InvalidMetadata) => return Err(PlanError::InvalidMetadata),
                Err(_) => high = lead_count - 1,
            }
        }
        let Some((lead_end, mut lead_batches)) = selected else {
            return Err(partition_stations(
                stations,
                metrics,
                &lead_indices[lead_start..lead_start + 1],
                lead_start,
                working_set_budget,
            )
            .err()
            .unwrap_or(PlanError::BudgetExceeded));
        };
        batches.append(&mut lead_batches);
        lead_start = lead_end;
    }
    let rows = batches.iter().try_fold(0_usize, |sum, batch| {
        sum.checked_add(batch.rows).ok_or(PlanError::Overflow)
    })?;
    let output_bytes = batches.iter().try_fold(0_usize, |sum, batch| {
        sum.checked_add(batch.output_bytes)
            .ok_or(PlanError::Overflow)
    })?;
    let max_working_set_bytes = batches
        .iter()
        .map(|batch| batch.working_set_bytes)
        .max()
        .unwrap_or(0);
    Ok(PlanBatches {
        batches,
        rows,
        output_bytes,
        max_working_set_bytes,
    })
}

fn partition_stations(
    stations: &[StationMatch],
    metrics: &[MetricArray],
    lead_indices: &[u64],
    lead_offset: usize,
    working_set_budget: usize,
) -> Result<Vec<Plan>, PlanError> {
    if stations.is_empty() {
        let mut plan = plan_station_reads(&[], metrics, lead_indices, working_set_budget)?;
        rebase_plan(&mut plan, 0, lead_offset);
        return Ok(vec![plan]);
    }
    let mut batches = Vec::new();
    let mut station_start = 0;
    while station_start < stations.len() {
        let mut low = 1;
        let mut high = stations.len() - station_start;
        let mut selected: Option<(usize, Plan)> = None;
        while low <= high {
            let station_count = low + (high - low) / 2;
            let station_end = station_start + station_count;
            match plan_station_reads(
                &stations[station_start..station_end],
                metrics,
                lead_indices,
                working_set_budget,
            ) {
                Ok(plan) => {
                    selected = Some((station_end, plan));
                    low = station_count + 1;
                }
                Err(PlanError::InvalidMetadata) => return Err(PlanError::InvalidMetadata),
                Err(_) => high = station_count - 1,
            }
        }
        let Some((station_end, mut plan)) = selected else {
            return Err(plan_station_reads(
                &stations[station_start..station_start + 1],
                metrics,
                lead_indices,
                working_set_budget,
            )
            .err()
            .unwrap_or(PlanError::BudgetExceeded));
        };
        rebase_plan(&mut plan, station_start, lead_offset);
        batches.push(plan);
        station_start = station_end;
    }
    Ok(batches)
}

fn rebase_plan(plan: &mut Plan, station_offset: usize, lead_offset: usize) {
    for scatter in &mut plan.scatter {
        scatter.station_index += station_offset;
        scatter.lead_index += lead_offset;
    }
}

fn validate_layout(layout: &ArrayLayout) -> Result<(), PlanError> {
    let rank = layout.shape.len();
    if layout.array_name.is_empty()
        || rank == 0
        || layout.shard_shape.len() != rank
        || layout.inner_shape.len() != rank
        || layout.element_bytes == 0
    {
        return Err(PlanError::InvalidMetadata);
    }
    let axes = [
        layout.init_axis,
        layout.lead_axis,
        layout.latitude_axis,
        layout.longitude_axis,
    ];
    if axes.iter().any(|&axis| axis >= rank)
        || axes
            .iter()
            .enumerate()
            .any(|(i, axis)| axes[..i].contains(axis))
    {
        return Err(PlanError::InvalidMetadata);
    }
    for axis in 0..rank {
        if layout.shape[axis] == 0 || layout.shard_shape[axis] == 0 || layout.inner_shape[axis] == 0
        {
            return Err(PlanError::InvalidMetadata);
        }
        if layout.inner_shape[axis] > layout.shard_shape[axis] {
            return Err(PlanError::InvalidMetadata);
        }
    }
    Ok(())
}

fn locate(layout: &ArrayLayout, indices: &[u64]) -> Result<(ChunkKey, usize, Vec<u64>), PlanError> {
    let mut shard = Vec::with_capacity(indices.len());
    let mut inner = Vec::with_capacity(indices.len());
    let mut local = Vec::with_capacity(indices.len());
    let mut extent = Vec::with_capacity(indices.len());
    for (axis, &index) in indices.iter().enumerate() {
        if index >= layout.shape[axis] {
            return Err(PlanError::InvalidMetadata);
        }
        let shard_coordinate = index / layout.shard_shape[axis];
        let in_shard = index % layout.shard_shape[axis];
        let inner_coordinate = in_shard / layout.inner_shape[axis];
        let inner_origin = shard_coordinate
            .checked_mul(layout.shard_shape[axis])
            .and_then(|v| v.checked_add(inner_coordinate.checked_mul(layout.inner_shape[axis])?))
            .ok_or(PlanError::Overflow)?;
        let length = layout.inner_shape[axis].min(layout.shape[axis] - inner_origin);
        shard.push(shard_coordinate);
        inner.push(inner_coordinate);
        local.push(in_shard % layout.inner_shape[axis]);
        extent.push(length);
    }
    let mut element_index = 0_usize;
    for axis in 0..local.len() {
        element_index = element_index
            .checked_mul(usize::try_from(extent[axis]).map_err(|_| PlanError::Overflow)?)
            .and_then(|v| v.checked_add(usize::try_from(local[axis]).ok()?))
            .ok_or(PlanError::Overflow)?;
    }
    Ok((
        ChunkKey {
            array_name: layout.array_name.clone(),
            shard,
            inner,
        },
        element_index,
        extent,
    ))
}

fn product_usize(values: &[u64]) -> Result<usize, PlanError> {
    values.iter().try_fold(1_usize, |product, &value| {
        product
            .checked_mul(usize::try_from(value).map_err(|_| PlanError::Overflow)?)
            .ok_or(PlanError::Overflow)
    })
}

fn build_runs(chunks: &[InnerChunk], metrics: &[MetricArray]) -> Result<Vec<ChunkRun>, PlanError> {
    // Sort references only for run construction; `chunks` and scatter preserve first-use order.
    let mut positions = BTreeMap::<String, Vec<(Vec<u64>, u64, usize)>>::new();
    for (chunk_index, chunk) in chunks.iter().enumerate() {
        let layout = metrics
            .iter()
            .find(|metric| metric.0.array_name == chunk.key.array_name)
            .ok_or(PlanError::InvalidMetadata)?;
        let grid = layout
            .0
            .shard_shape
            .iter()
            .zip(&layout.0.inner_shape)
            .map(|(shard, inner)| shard / inner + u64::from(shard % inner != 0))
            .collect::<Vec<_>>();
        let ordinal =
            chunk
                .key
                .inner
                .iter()
                .zip(grid)
                .try_fold(0_u64, |value, (&coordinate, count)| {
                    value
                        .checked_mul(count)
                        .and_then(|v| v.checked_add(coordinate))
                        .ok_or(PlanError::Overflow)
                })?;
        positions
            .entry(chunk.key.array_name.clone())
            .or_default()
            .push((chunk.key.shard.clone(), ordinal, chunk_index));
    }
    let mut runs = Vec::new();
    for (array_name, mut entries) in positions {
        entries.sort_by(|left, right| left.0.cmp(&right.0).then(left.1.cmp(&right.1)));
        let mut current: Option<ChunkRun> = None;
        for (shard, ordinal, chunk_index) in entries {
            match current.as_mut() {
                Some(run)
                    if run.shard == shard
                        && run
                            .first_inner_ordinal
                            .checked_add(run.chunk_indices.len() as u64)
                            == Some(ordinal) =>
                {
                    run.chunk_indices.push(chunk_index)
                }
                Some(_) => {
                    runs.push(current.take().expect("present"));
                    current = Some(ChunkRun {
                        array_name: array_name.clone(),
                        shard,
                        first_inner_ordinal: ordinal,
                        chunk_indices: vec![chunk_index],
                    });
                }
                None => {
                    current = Some(ChunkRun {
                        array_name: array_name.clone(),
                        shard,
                        first_inner_ordinal: ordinal,
                        chunk_indices: vec![chunk_index],
                    })
                }
            }
        }
        if let Some(run) = current {
            runs.push(run);
        }
    }
    Ok(runs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matched(id: &str, lat: usize, lon: usize) -> StationMatch {
        StationMatch {
            station_id: id.to_owned(),
            latitude: 0.0,
            longitude: 0.0,
            result: StationMatchResult::Matched {
                latitude_index: lat,
                longitude_index: lon,
                grid_latitude: 0.0,
                grid_longitude: 0.0,
                distance_m: 0.0,
            },
        }
    }

    fn metric(name: &str, shape: Vec<u64>, shard: Vec<u64>, inner: Vec<u64>) -> MetricArray {
        MetricArray(ArrayLayout {
            array_name: name.to_owned(),
            shape,
            shard_shape: shard,
            inner_shape: inner,
            init_axis: 0,
            lead_axis: 1,
            latitude_axis: 2,
            longitude_axis: 3,
            init_index: 0,
            element_bytes: 8,
        })
    }

    #[test]
    fn zarr_duplicate_stations_keep_ids_and_share_cell_chunk() {
        let stations = [matched("station-a", 1, 2), matched("station-b", 1, 2)];
        let plan = plan_station_reads(
            &stations,
            &[metric(
                "temperature_2m_mean",
                vec![1, 3, 4, 4],
                vec![1, 4, 4, 4],
                vec![1, 2, 2, 2],
            )],
            &[0, 2],
            4096,
        )
        .unwrap();
        assert_eq!(plan.rows, 4);
        assert_eq!(plan.chunks.len(), 2);
        assert_eq!(
            plan.scatter
                .iter()
                .map(|row| row.station_index)
                .collect::<Vec<_>>(),
            [0, 0, 1, 1]
        );
        assert_ne!(
            stations[plan.scatter[0].station_index].station_id,
            stations[plan.scatter[2].station_index].station_id
        );
        assert_eq!(plan.scatter[0].chunk_index, plan.scatter[2].chunk_index);
        assert_eq!(plan.scatter[1].chunk_index, plan.scatter[3].chunk_index);
    }

    #[test]
    fn zarr_deduplicates_shared_chunks_across_cells() {
        let plan = plan_station_reads(
            &[matched("a", 0, 0), matched("b", 1, 1)],
            &[metric(
                "m",
                vec![1, 2, 4, 4],
                vec![1, 2, 4, 4],
                vec![1, 2, 2, 2],
            )],
            &[1],
            4096,
        )
        .unwrap();
        assert_eq!(plan.rows, 2);
        assert_eq!(plan.chunks.len(), 1);
        assert_eq!(plan.scatter[0].chunk_index, plan.scatter[1].chunk_index);
    }

    #[test]
    fn zarr_sparse_sites_do_not_plan_bounding_box_or_bridge_gaps() {
        let plan = plan_station_reads(
            &[matched("west", 0, 0), matched("east", 7, 7)],
            &[metric(
                "m",
                vec![1, 1, 8, 8],
                vec![1, 1, 8, 8],
                vec![1, 1, 2, 2],
            )],
            &[0],
            4096,
        )
        .unwrap();
        assert_eq!(plan.chunks.len(), 2);
        assert_eq!(plan.runs.len(), 2);
        assert!(plan.runs.iter().all(|run| run.chunk_indices.len() == 1));
    }

    #[test]
    fn zarr_tail_element_index_uses_clipped_extent() {
        let plan = plan_station_reads(
            &[matched("edge", 4, 3)],
            &[metric(
                "m",
                vec![1, 1, 5, 5],
                vec![1, 1, 5, 5],
                vec![1, 1, 2, 2],
            )],
            &[0],
            4096,
        )
        .unwrap();
        assert_eq!(plan.chunks[0].extent, [1, 1, 1, 2]);
        assert_eq!(plan.scatter[0].element_index, 1);
    }

    #[test]
    fn zarr_tail_inner_chunk_has_clipped_extent_and_scatter_order() {
        let plan = plan_station_reads(
            &[matched("a", 4, 4)],
            &[metric(
                "m",
                vec![1, 2, 5, 5],
                vec![1, 2, 5, 5],
                vec![1, 2, 2, 2],
            )],
            &[1, 0],
            4096,
        )
        .unwrap();
        assert_eq!(
            plan.scatter
                .iter()
                .map(|row| row.lead_index)
                .collect::<Vec<_>>(),
            [0, 1]
        );
        assert_eq!(
            plan.scatter
                .iter()
                .map(|row| row.coordinate_index)
                .collect::<Vec<_>>(),
            [1, 0]
        );
        assert_eq!(plan.chunks[0].extent, [1, 2, 1, 1]);
        assert_eq!(plan.chunks[0].decoded_bytes, 2 * std::mem::size_of::<f64>());
        assert_eq!(plan.scatter[0].element_index, 1);
    }

    #[test]
    fn zarr_rejects_budget_and_checked_size_overflow() {
        let layout = metric("m", vec![1, 2, 4, 4], vec![1, 2, 4, 4], vec![1, 2, 2, 2]);
        assert_eq!(
            plan_station_reads(&[matched("a", 0, 0)], &[layout], &[0], 1).unwrap_err(),
            PlanError::BudgetExceeded
        );
        let huge = metric(
            "huge",
            vec![1, 1, u64::MAX, u64::MAX],
            vec![1, 1, u64::MAX, u64::MAX],
            vec![1, 1, u64::MAX, u64::MAX],
        );
        assert_eq!(
            plan_station_reads(&[matched("a", 0, 0)], &[huge], &[0], usize::MAX).unwrap_err(),
            PlanError::Overflow
        );
    }

    #[test]
    fn zarr_batches_lead_windows_and_reconstructs_original_row_order() {
        let stations = [matched("a", 0, 0), matched("b", 1, 0)];
        let batch = plan_station_read_batches(
            &stations,
            &[metric(
                "m",
                vec![1, 4, 2, 1],
                vec![1, 4, 2, 1],
                vec![1, 1, 1, 1],
            )],
            &[0, 1, 2, 3],
            140,
        )
        .unwrap();
        assert_eq!(batch.rows, 8);
        assert_eq!(batch.batches.len(), 4);
        assert!(batch.max_working_set_bytes <= 140);

        let mut rows = batch
            .batches
            .iter()
            .flat_map(|plan| plan.scatter.iter())
            .map(|row| (row.station_index, row.metric_index, row.lead_index))
            .collect::<Vec<_>>();
        rows.sort_unstable();
        assert_eq!(
            rows,
            (0..2)
                .flat_map(|station| (0..4).map(move |lead| (station, 0, lead)))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn zarr_batches_station_subsets_when_single_lead_needs_splitting() {
        let batch = plan_station_read_batches(
            &[matched("a", 0, 0), matched("b", 1, 0)],
            &[metric(
                "m",
                vec![1, 1, 2, 1],
                vec![1, 1, 2, 1],
                vec![1, 1, 1, 1],
            )],
            &[0],
            80,
        )
        .unwrap();
        assert_eq!(batch.batches.len(), 2);
        assert_eq!(
            batch
                .batches
                .iter()
                .map(|plan| plan.scatter[0].station_index)
                .collect::<Vec<_>>(),
            [0, 1]
        );
        assert!(
            batch
                .batches
                .iter()
                .all(|plan| plan.working_set_bytes <= 80)
        );
    }

    #[test]
    fn zarr_batching_rejects_irreducible_over_budget_request() {
        assert_eq!(
            plan_station_read_batches(
                &[matched("a", 0, 0)],
                &[metric(
                    "m",
                    vec![1, 1, 1, 1],
                    vec![1, 1, 1, 1],
                    vec![1, 1, 1, 1]
                )],
                &[0],
                63,
            )
            .unwrap_err(),
            PlanError::BudgetExceeded
        );
    }
}
