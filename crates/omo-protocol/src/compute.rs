//! Declarative WGSL compute graph types and static validation.
//!
//! Graph validation is deliberately limited to protocol-level facts: registered
//! sources, references, node kinds, acyclicity, and provenance. It does not compile
//! or execute WGSL.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::map::ValueProvenance;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InterpMode {
    Nearest,
    Bilinear,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    Hypot,
    Min,
    Max,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompareOp {
    Gt,
    Ge,
    Lt,
    Le,
    Eq,
    Ne,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ComputeGraph {
    pub output_node: String,
    pub nodes: Vec<ComputeNode>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ComputeNode {
    Sample {
        id: String,
        source_id: String,
        interp: InterpMode,
    },
    Binary {
        id: String,
        func: BinaryOp,
        lhs: String,
        rhs: String,
    },
    Mask {
        id: String,
        input: String,
        condition: CompareOp,
        threshold: f32,
    },
    Colorize {
        id: String,
        input: String,
        palette: String,
        range: [f32; 2],
    },
}

impl ComputeNode {
    fn id(&self) -> &str {
        match self {
            Self::Sample { id, .. }
            | Self::Binary { id, .. }
            | Self::Mask { id, .. }
            | Self::Colorize { id, .. } => id,
        }
    }

    fn input_nodes(&self) -> Vec<&str> {
        match self {
            Self::Sample { .. } => Vec::new(),
            Self::Binary { lhs, rhs, .. } => vec![lhs, rhs],
            Self::Mask { input, .. } | Self::Colorize { input, .. } => vec![input],
        }
    }
}

/// Successful static validation result for a compute graph.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ComputeGraphValidation {
    pub valid: bool,
    /// Worst-case provenance at `ComputeGraph::output_node`.
    pub output_provenance: ValueProvenance,
    /// Stable topological order, choosing the lexicographically smallest ready ID.
    pub topo_order: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Error)]
pub enum ComputeGraphValidationError {
    #[error("compute graph must contain at least one node")]
    EmptyGraph,
    #[error("duplicate compute node ID `{node_id}`")]
    DuplicateNodeId { node_id: String },
    #[error("compute graph output node `{node_id}` does not exist")]
    MissingOutputNode { node_id: String },
    #[error("node `{node_id}` references missing node `{referenced_node_id}`")]
    MissingNodeReference {
        node_id: String,
        referenced_node_id: String,
    },
    #[error("sample node `{node_id}` references unregistered source `{source_id}`")]
    MissingSource { node_id: String, source_id: String },
    #[error("compute graph contains a cycle")]
    Cycle,
    #[error("numeric node `{node_id}` cannot consume DisplayOnly input `{input_node_id}`")]
    DisplayOnlyInNumericOperation {
        node_id: String,
        input_node_id: String,
    },
    #[error("visual node `{input_node_id}` cannot be consumed by `{node_id}`")]
    VisualNodeUsedAsInput {
        node_id: String,
        input_node_id: String,
    },
    #[error("Colorize node `{node_id}` has an invalid range")]
    InvalidColorizeRange { node_id: String },
    #[error("Mask node `{node_id}` has a non-finite threshold")]
    InvalidMaskThreshold { node_id: String },
    #[error("Colorize node `{node_id}` has a non-finite range")]
    NonFiniteColorizeRange { node_id: String },
    #[error("Colorize node `{node_id}` requires a numeric input; `{input_node_id}` is DisplayOnly")]
    ColorizeRequiresNumericInput {
        node_id: String,
        input_node_id: String,
    },
}

impl ComputeGraph {
    /// Validate references, graph structure, node types, and provenance.
    ///
    /// `registered_sources` maps source IDs to their trust provenance. All nodes
    /// are validated, including nodes that are not reachable from the output.
    pub fn validate(
        &self,
        registered_sources: &BTreeMap<String, ValueProvenance>,
    ) -> Result<ComputeGraphValidation, ComputeGraphValidationError> {
        if self.nodes.is_empty() {
            return Err(ComputeGraphValidationError::EmptyGraph);
        }

        let mut node_indices = BTreeMap::new();
        for (index, node) in self.nodes.iter().enumerate() {
            if node_indices.insert(node.id(), index).is_some() {
                return Err(ComputeGraphValidationError::DuplicateNodeId {
                    node_id: node.id().to_owned(),
                });
            }
        }

        if !node_indices.contains_key(self.output_node.as_str()) {
            return Err(ComputeGraphValidationError::MissingOutputNode {
                node_id: self.output_node.clone(),
            });
        }

        let mut indegrees: BTreeMap<String, usize> = node_indices
            .keys()
            .map(|id| ((*id).to_owned(), 0))
            .collect();
        let mut dependents: BTreeMap<String, BTreeSet<String>> = node_indices
            .keys()
            .map(|id| ((*id).to_owned(), BTreeSet::new()))
            .collect();

        for node in &self.nodes {
            if let ComputeNode::Sample { id, source_id, .. } = node {
                if !registered_sources.contains_key(source_id) {
                    return Err(ComputeGraphValidationError::MissingSource {
                        node_id: id.clone(),
                        source_id: source_id.clone(),
                    });
                }
            }

            let mut unique_inputs = BTreeSet::new();
            for input_id in node.input_nodes() {
                if !node_indices.contains_key(input_id) {
                    return Err(ComputeGraphValidationError::MissingNodeReference {
                        node_id: node.id().to_owned(),
                        referenced_node_id: input_id.to_owned(),
                    });
                }
                unique_inputs.insert(input_id.to_owned());
            }
            for input_id in unique_inputs {
                *indegrees
                    .get_mut(node.id())
                    .expect("every node ID was inserted above") += 1;
                dependents
                    .get_mut(&input_id)
                    .expect("input reference was checked above")
                    .insert(node.id().to_owned());
            }
        }

        let mut ready: BTreeSet<String> = indegrees
            .iter()
            .filter_map(|(id, degree)| (*degree == 0).then_some(id.clone()))
            .collect();
        let mut topo_order = Vec::with_capacity(self.nodes.len());
        while let Some(id) = ready.pop_first() {
            topo_order.push(id.clone());
            for dependent in dependents
                .get(&id)
                .expect("every node ID has a dependent set")
            {
                let degree = indegrees
                    .get_mut(dependent)
                    .expect("every dependent is a registered node");
                *degree -= 1;
                if *degree == 0 {
                    ready.insert(dependent.clone());
                }
            }
        }
        if topo_order.len() != self.nodes.len() {
            return Err(ComputeGraphValidationError::Cycle);
        }

        let mut provenance_by_node = BTreeMap::new();
        let mut visual_nodes = BTreeSet::new();
        for node_id in &topo_order {
            let node = &self.nodes[*node_indices
                .get(node_id.as_str())
                .expect("topological order contains registered node IDs")];
            let provenance = match node {
                ComputeNode::Sample { source_id, .. } => {
                    let provenance = *registered_sources
                        .get(source_id)
                        .expect("source registration was checked above");
                    if provenance == ValueProvenance::DisplayOnly {
                        visual_nodes.insert(node_id.clone());
                    }
                    provenance
                }
                ComputeNode::Binary { lhs, rhs, .. } => {
                    let lhs_provenance = input_provenance(&provenance_by_node, lhs);
                    let rhs_provenance = input_provenance(&provenance_by_node, rhs);
                    reject_display_only(node_id, lhs, lhs_provenance)?;
                    reject_display_only(node_id, rhs, rhs_provenance)?;
                    reject_visual_input(node_id, lhs, &visual_nodes)?;
                    reject_visual_input(node_id, rhs, &visual_nodes)?;
                    lhs_provenance.max(rhs_provenance)
                }
                ComputeNode::Mask {
                    input,
                    threshold,
                    id,
                    ..
                } => {
                    if !threshold.is_finite() {
                        return Err(ComputeGraphValidationError::InvalidMaskThreshold {
                            node_id: id.clone(),
                        });
                    }
                    let input_provenance = input_provenance(&provenance_by_node, input);
                    reject_display_only(node_id, input, input_provenance)?;
                    reject_visual_input(node_id, input, &visual_nodes)?;
                    input_provenance
                }
                ComputeNode::Colorize {
                    input, range, id, ..
                } => {
                    if range.iter().any(|value| !value.is_finite()) {
                        return Err(ComputeGraphValidationError::NonFiniteColorizeRange {
                            node_id: id.clone(),
                        });
                    }
                    if range[0] >= range[1] {
                        return Err(ComputeGraphValidationError::InvalidColorizeRange {
                            node_id: id.clone(),
                        });
                    }
                    let input_provenance = input_provenance(&provenance_by_node, input);
                    if visual_nodes.contains(input)
                        && input_provenance != ValueProvenance::DisplayOnly
                    {
                        return Err(ComputeGraphValidationError::VisualNodeUsedAsInput {
                            node_id: node_id.clone(),
                            input_node_id: input.clone(),
                        });
                    }
                    if input_provenance == ValueProvenance::DisplayOnly {
                        return Err(ComputeGraphValidationError::ColorizeRequiresNumericInput {
                            node_id: node_id.clone(),
                            input_node_id: input.clone(),
                        });
                    }
                    visual_nodes.insert(node_id.clone());
                    input_provenance
                }
            };
            provenance_by_node.insert(node_id.clone(), provenance);
        }

        Ok(ComputeGraphValidation {
            valid: true,
            output_provenance: *provenance_by_node
                .get(&self.output_node)
                .expect("the output node was validated"),
            topo_order,
        })
    }
}

fn input_provenance(
    provenance_by_node: &BTreeMap<String, ValueProvenance>,
    input_node_id: &str,
) -> ValueProvenance {
    *provenance_by_node
        .get(input_node_id)
        .expect("topological order places inputs before consumers")
}

fn reject_visual_input(
    node_id: &str,
    input_node_id: &str,
    visual_nodes: &BTreeSet<String>,
) -> Result<(), ComputeGraphValidationError> {
    if visual_nodes.contains(input_node_id) {
        return Err(ComputeGraphValidationError::VisualNodeUsedAsInput {
            node_id: node_id.to_owned(),
            input_node_id: input_node_id.to_owned(),
        });
    }
    Ok(())
}

fn reject_display_only(
    node_id: &str,
    input_node_id: &str,
    provenance: ValueProvenance,
) -> Result<(), ComputeGraphValidationError> {
    if provenance == ValueProvenance::DisplayOnly {
        return Err(ComputeGraphValidationError::DisplayOnlyInNumericOperation {
            node_id: node_id.to_owned(),
            input_node_id: input_node_id.to_owned(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        BinaryOp, CompareOp, ComputeGraph, ComputeGraphValidationError as ValidationError,
        ComputeNode, InterpMode,
    };
    use crate::map::ValueProvenance;
    use std::collections::BTreeMap;

    fn sources(entries: &[(&str, ValueProvenance)]) -> BTreeMap<String, ValueProvenance> {
        entries
            .iter()
            .map(|(id, provenance)| ((*id).to_owned(), *provenance))
            .collect()
    }

    fn sample(id: &str, source_id: &str) -> ComputeNode {
        ComputeNode::Sample {
            id: id.to_owned(),
            source_id: source_id.to_owned(),
            interp: InterpMode::Bilinear,
        }
    }

    #[test]
    fn validate_rejects_non_finite_and_degenerate_numeric_parameters() {
        let mask = ComputeGraph {
            output_node: "mask".into(),
            nodes: vec![
                sample("s", "field"),
                ComputeNode::Mask {
                    id: "mask".into(),
                    input: "s".into(),
                    condition: CompareOp::Gt,
                    threshold: f32::NAN,
                },
            ],
        };
        assert!(matches!(
            mask.validate(&sources(&[("field", ValueProvenance::NativeNumeric)])),
            Err(ValidationError::InvalidMaskThreshold { .. })
        ));
        let colorize = ComputeGraph {
            output_node: "color".into(),
            nodes: vec![
                sample("s", "field"),
                ComputeNode::Colorize {
                    id: "color".into(),
                    input: "s".into(),
                    palette: "turbo".into(),
                    range: [1.0, 1.0],
                },
            ],
        };
        assert!(matches!(
            colorize.validate(&sources(&[("field", ValueProvenance::NativeNumeric)])),
            Err(ValidationError::InvalidColorizeRange { .. })
        ));
    }

    #[test]
    fn validate_rejects_empty_graph_and_missing_output_node() {
        let empty = ComputeGraph {
            output_node: "out".to_owned(),
            nodes: vec![],
        };
        assert_eq!(
            empty.validate(&sources(&[])),
            Err(ValidationError::EmptyGraph)
        );

        let missing_output = ComputeGraph {
            output_node: "out".to_owned(),
            nodes: vec![sample("input", "source")],
        };
        assert_eq!(
            missing_output.validate(&sources(&[("source", ValueProvenance::NativeNumeric)])),
            Err(ValidationError::MissingOutputNode {
                node_id: "out".to_owned(),
            })
        );
    }

    #[test]
    fn validate_rejects_duplicate_node_ids() {
        let graph = ComputeGraph {
            output_node: "sample".to_owned(),
            nodes: vec![sample("sample", "source"), sample("sample", "source")],
        };
        assert_eq!(
            graph.validate(&sources(&[("source", ValueProvenance::NativeNumeric)])),
            Err(ValidationError::DuplicateNodeId {
                node_id: "sample".to_owned(),
            })
        );
    }

    #[test]
    fn validate_rejects_missing_node_references_and_sources() {
        let missing_node = ComputeGraph {
            output_node: "sum".to_owned(),
            nodes: vec![
                sample("left", "source"),
                ComputeNode::Binary {
                    id: "sum".to_owned(),
                    func: BinaryOp::Add,
                    lhs: "left".to_owned(),
                    rhs: "missing".to_owned(),
                },
            ],
        };
        assert_eq!(
            missing_node.validate(&sources(&[("source", ValueProvenance::NativeNumeric)])),
            Err(ValidationError::MissingNodeReference {
                node_id: "sum".to_owned(),
                referenced_node_id: "missing".to_owned(),
            })
        );

        let missing_source = ComputeGraph {
            output_node: "sample".to_owned(),
            nodes: vec![sample("sample", "unregistered")],
        };
        assert_eq!(
            missing_source.validate(&sources(&[])),
            Err(ValidationError::MissingSource {
                node_id: "sample".to_owned(),
                source_id: "unregistered".to_owned(),
            })
        );
    }

    #[test]
    fn validate_rejects_cycles() {
        let graph = ComputeGraph {
            output_node: "left".to_owned(),
            nodes: vec![
                ComputeNode::Mask {
                    id: "left".to_owned(),
                    input: "right".to_owned(),
                    condition: CompareOp::Gt,
                    threshold: 0.0,
                },
                ComputeNode::Mask {
                    id: "right".to_owned(),
                    input: "left".to_owned(),
                    condition: CompareOp::Lt,
                    threshold: 1.0,
                },
            ],
        };
        assert_eq!(graph.validate(&sources(&[])), Err(ValidationError::Cycle));
    }

    #[test]
    fn validate_rejects_display_only_values_in_numeric_operations() {
        let binary = ComputeGraph {
            output_node: "sum".to_owned(),
            nodes: vec![
                sample("display", "basemap"),
                sample("numeric", "field"),
                ComputeNode::Binary {
                    id: "sum".to_owned(),
                    func: BinaryOp::Add,
                    lhs: "display".to_owned(),
                    rhs: "numeric".to_owned(),
                },
            ],
        };
        assert_eq!(
            binary.validate(&sources(&[
                ("basemap", ValueProvenance::DisplayOnly),
                ("field", ValueProvenance::NativeNumeric),
            ])),
            Err(ValidationError::DisplayOnlyInNumericOperation {
                node_id: "sum".to_owned(),
                input_node_id: "display".to_owned(),
            })
        );

        let mask = ComputeGraph {
            output_node: "masked".to_owned(),
            nodes: vec![
                sample("display", "basemap"),
                ComputeNode::Mask {
                    id: "masked".to_owned(),
                    input: "display".to_owned(),
                    condition: CompareOp::Ne,
                    threshold: 0.0,
                },
            ],
        };
        assert_eq!(
            mask.validate(&sources(&[("basemap", ValueProvenance::DisplayOnly)])),
            Err(ValidationError::DisplayOnlyInNumericOperation {
                node_id: "masked".to_owned(),
                input_node_id: "display".to_owned(),
            })
        );
    }

    #[test]
    fn validate_keeps_colorize_as_a_numeric_provenance_preserving_sink() {
        let valid = ComputeGraph {
            output_node: "color".to_owned(),
            nodes: vec![
                sample("sample", "field"),
                ComputeNode::Colorize {
                    id: "color".to_owned(),
                    input: "sample".to_owned(),
                    palette: "turbo".to_owned(),
                    range: [0.0, 1.0],
                },
            ],
        };
        let result = valid
            .validate(&sources(&[("field", ValueProvenance::NativeNumeric)]))
            .unwrap();
        assert_eq!(result.output_provenance, ValueProvenance::NativeNumeric);
        assert_eq!(result.topo_order, ["sample", "color"]);

        let downstream_binary = ComputeGraph {
            output_node: "sum".to_owned(),
            nodes: vec![
                sample("sample", "field"),
                ComputeNode::Colorize {
                    id: "color".to_owned(),
                    input: "sample".to_owned(),
                    palette: "turbo".to_owned(),
                    range: [0.0, 1.0],
                },
                ComputeNode::Binary {
                    id: "sum".to_owned(),
                    func: BinaryOp::Add,
                    lhs: "color".to_owned(),
                    rhs: "sample".to_owned(),
                },
            ],
        };
        assert_eq!(
            downstream_binary.validate(&sources(&[("field", ValueProvenance::NativeNumeric)])),
            Err(ValidationError::VisualNodeUsedAsInput {
                node_id: "sum".to_owned(),
                input_node_id: "color".to_owned(),
            })
        );

        let colorize_display_only = ComputeGraph {
            output_node: "color".to_owned(),
            nodes: vec![
                sample("sample", "basemap"),
                ComputeNode::Colorize {
                    id: "color".to_owned(),
                    input: "sample".to_owned(),
                    palette: "turbo".to_owned(),
                    range: [0.0, 1.0],
                },
            ],
        };
        assert_eq!(
            colorize_display_only.validate(&sources(&[("basemap", ValueProvenance::DisplayOnly,)])),
            Err(ValidationError::ColorizeRequiresNumericInput {
                node_id: "color".to_owned(),
                input_node_id: "sample".to_owned(),
            })
        );
    }

    #[test]
    fn validate_propagates_worst_case_provenance_with_stable_topological_order() {
        let graph = ComputeGraph {
            output_node: "color".to_owned(),
            // Deliberately not in dependency or lexical order.
            nodes: vec![
                ComputeNode::Colorize {
                    id: "color".to_owned(),
                    input: "mask".to_owned(),
                    palette: "viridis".to_owned(),
                    range: [-5.0, 5.0],
                },
                ComputeNode::Mask {
                    id: "mask".to_owned(),
                    input: "diff".to_owned(),
                    condition: CompareOp::Ge,
                    threshold: 0.0,
                },
                ComputeNode::Binary {
                    id: "diff".to_owned(),
                    func: BinaryOp::Sub,
                    lhs: "radar".to_owned(),
                    rhs: "field".to_owned(),
                },
                sample("radar", "palette_radar"),
                sample("field", "native_field"),
            ],
        };
        let registered_sources = sources(&[
            ("native_field", ValueProvenance::NativeNumeric),
            ("palette_radar", ValueProvenance::PaletteDecoded),
        ]);
        let result = graph.validate(&registered_sources).unwrap();
        assert!(result.valid);
        assert_eq!(result.output_provenance, ValueProvenance::PaletteDecoded);
        assert_eq!(
            result.topo_order,
            ["field", "radar", "diff", "mask", "color"]
        );

        let mut permuted_graph = graph.clone();
        permuted_graph.nodes.reverse();
        let permuted_result = permuted_graph.validate(&registered_sources).unwrap();
        assert_eq!(permuted_result.topo_order, result.topo_order);
        assert_eq!(permuted_result.output_provenance, result.output_provenance);
    }

    #[test]
    fn compute_node_uses_stable_tagged_serde_names() {
        let node = ComputeNode::Binary {
            id: "difference".to_owned(),
            func: BinaryOp::Sub,
            lhs: "a".to_owned(),
            rhs: "b".to_owned(),
        };
        let json = serde_json::to_value(&node).unwrap();
        assert_eq!(json["kind"], "binary");
        assert_eq!(json["func"], "sub");
        assert_eq!(serde_json::from_value::<ComputeNode>(json).unwrap(), node);
    }
}
