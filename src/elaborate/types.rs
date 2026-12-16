use std::fmt;

use crate::ast::PortDir;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ResetKind {
    pub sync: bool,
    pub active_high: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ScalarType {
    Bool,
    Bits(usize),
    UInt(usize),
    SInt(usize),
    Enum { name: String, width: usize },
}

impl ScalarType {
    pub fn width(&self) -> usize {
        match self {
            ScalarType::Bool => 1,
            ScalarType::Bits(w)
            | ScalarType::UInt(w)
            | ScalarType::SInt(w)
            | ScalarType::Enum { width: w, .. } => *w,
        }
    }

    pub fn is_signed(&self) -> bool {
        matches!(self, ScalarType::SInt(_))
    }

    pub fn is_arithmetic(&self) -> bool {
        matches!(self, ScalarType::UInt(_) | ScalarType::SInt(_))
    }

    pub fn display_name(&self) -> String {
        self.to_string()
    }
}

impl fmt::Display for ScalarType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ScalarType::Bool => f.write_str("Bool"),
            ScalarType::Bits(w) => write!(f, "Bits<{w}>"),
            ScalarType::UInt(w) => write!(f, "UInt<{w}>"),
            ScalarType::SInt(w) => write!(f, "SInt<{w}>"),
            ScalarType::Enum { name, .. } => f.write_str(name),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FieldDir {
    In,
    Out,
}

impl FieldDir {
    pub fn flip(self) -> FieldDir {
        match self {
            FieldDir::In => FieldDir::Out,
            FieldDir::Out => FieldDir::In,
        }
    }

    pub fn from_port_dir(dir: PortDir) -> FieldDir {
        match dir {
            PortDir::In | PortDir::Slave => FieldDir::In,
            PortDir::Out | PortDir::Master => FieldDir::Out,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundleField {
    pub name: String,
    /// Direction in the bundle's master orientation.
    /// For nested `Bundle` (or `Vec` of `Bundle`) fields, `FieldDir::Out` represents
    /// `master` (preserve child directions) and `FieldDir::In` represents `slave`
    /// (flip child directions).
    pub dir: FieldDir,
    pub ty: ResolvedType,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedBundle {
    pub name: String,
    pub fields: Vec<BundleField>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedType {
    Scalar(ScalarType),
    Clock,
    Reset(ResetKind),
    Bundle(ResolvedBundle),
    Vec {
        elem: Box<ResolvedType>,
        len: usize,
    },
}

impl ResolvedType {
    pub fn is_scalar(&self) -> bool {
        matches!(self, ResolvedType::Scalar(_))
    }

    pub fn as_scalar(&self) -> Option<&ScalarType> {
        match self {
            ResolvedType::Scalar(s) => Some(s),
            _ => None,
        }
    }

    pub fn is_bundle(&self) -> bool {
        matches!(self, ResolvedType::Bundle(_))
    }

    /// Recursively returns `true` if this type is or contains a `Clock` or `Reset`
    /// (including inside `Bundle` fields or `Vec` elements).
    pub fn contains_clock_or_reset(&self) -> bool {
        match self {
            ResolvedType::Clock | ResolvedType::Reset(_) => true,
            ResolvedType::Scalar(_) => false,
            ResolvedType::Bundle(bundle) => {
                bundle.fields.iter().any(|f| f.ty.contains_clock_or_reset())
            }
            ResolvedType::Vec { elem, .. } => elem.contains_clock_or_reset(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlatPortType {
    Scalar(ScalarType),
    Clock,
    Reset(ResetKind),
}

impl FlatPortType {
    pub fn width(&self) -> usize {
        match self {
            FlatPortType::Scalar(s) => s.width(),
            FlatPortType::Clock | FlatPortType::Reset(_) => 1,
        }
    }

    pub fn is_signed(&self) -> bool {
        match self {
            FlatPortType::Scalar(s) => s.is_signed(),
            FlatPortType::Clock | FlatPortType::Reset(_) => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlatPortSpec {
    pub name: String,
    pub dir: FieldDir,
    pub ty: FlatPortType,
}

/// Flattens a module port declaration into individual Verilog-level scalar/clock/reset ports.
pub fn flatten_port(prefix: &str, dir: PortDir, ty: &ResolvedType) -> Vec<FlatPortSpec> {
    let mut out = Vec::new();
    flatten_port_rec(prefix, FieldDir::from_port_dir(dir), ty, &mut out);
    out
}

fn flatten_port_rec(
    prefix: &str,
    dir: FieldDir,
    ty: &ResolvedType,
    out: &mut Vec<FlatPortSpec>,
) {
    match ty {
        ResolvedType::Scalar(s) => out.push(FlatPortSpec {
            name: prefix.to_string(),
            dir,
            ty: FlatPortType::Scalar(s.clone()),
        }),
        ResolvedType::Clock => out.push(FlatPortSpec {
            name: prefix.to_string(),
            dir,
            ty: FlatPortType::Clock,
        }),
        ResolvedType::Reset(rk) => out.push(FlatPortSpec {
            name: prefix.to_string(),
            dir,
            ty: FlatPortType::Reset(*rk),
        }),
        ResolvedType::Bundle(bundle) => {
            let flip = dir == FieldDir::In;
            for field in &bundle.fields {
                let field_dir = if flip { field.dir.flip() } else { field.dir };
                let child_prefix = format!("{prefix}_{}", field.name);
                flatten_port_rec(&child_prefix, field_dir, &field.ty, out);
            }
        }
        ResolvedType::Vec { elem, len } => {
            for i in 0..*len {
                let child_prefix = format!("{prefix}_{i}");
                flatten_port_rec(&child_prefix, dir, elem, out);
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlatSignalSpec {
    pub name: String,
    pub ty: ScalarType,
    pub array_len: Option<usize>,
}

/// Flattens an internal `wire` / `reg` type into Verilog-2001 signal declarations.
///
/// - A single-dimensional scalar `Vec<Scalar, N>` is preserved as a native Verilog-2001
///   2D array (`array_len: Some(N)`).
/// - For nested `Vec` (e.g., `Vec<Vec<Scalar, N>, M>`), outer dimensions are recursively
///   flattened as `<prefix>_0`, `<prefix>_1`, ..., while the innermost `Vec<Scalar, N>` is
///   preserved as `array_len: Some(N)`.
/// - `Bundle` and `Vec<Bundle, N>` are recursively flattened into individual scalar signals.
/// - Callers must validate with [`ResolvedType::contains_clock_or_reset`] first; any
///   `Clock` or `Reset` leaves encountered here are skipped.
pub fn flatten_signal_type(prefix: &str, ty: &ResolvedType) -> Vec<FlatSignalSpec> {
    let mut out = Vec::new();
    flatten_signal_rec(prefix, ty, &mut out);
    out
}

fn flatten_signal_rec(prefix: &str, ty: &ResolvedType, out: &mut Vec<FlatSignalSpec>) {
    match ty {
        ResolvedType::Scalar(s) => out.push(FlatSignalSpec {
            name: prefix.to_string(),
            ty: s.clone(),
            array_len: None,
        }),
        ResolvedType::Vec { elem, len } => {
            if *len == 0 {
                return;
            }
            if let ResolvedType::Scalar(s) = elem.as_ref() {
                out.push(FlatSignalSpec {
                    name: prefix.to_string(),
                    ty: s.clone(),
                    array_len: Some(*len),
                });
            } else {
                for i in 0..*len {
                    let child_prefix = format!("{prefix}_{i}");
                    flatten_signal_rec(&child_prefix, elem, out);
                }
            }
        }
        ResolvedType::Bundle(bundle) => {
            for field in &bundle.fields {
                let child_prefix = format!("{prefix}_{}", field.name);
                flatten_signal_rec(&child_prefix, &field.ty, out);
            }
        }
        ResolvedType::Clock | ResolvedType::Reset(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn handshake_bundle(width: usize) -> ResolvedBundle {
        ResolvedBundle {
            name: "Handshake".to_string(),
            fields: vec![
                BundleField {
                    name: "valid".to_string(),
                    dir: FieldDir::Out,
                    ty: ResolvedType::Scalar(ScalarType::Bool),
                },
                BundleField {
                    name: "ready".to_string(),
                    dir: FieldDir::In,
                    ty: ResolvedType::Scalar(ScalarType::Bool),
                },
                BundleField {
                    name: "data".to_string(),
                    dir: FieldDir::Out,
                    ty: ResolvedType::Scalar(ScalarType::UInt(width)),
                },
            ],
        }
    }

    #[test]
    fn scalar_type_properties_and_display() {
        let bool_ty = ScalarType::Bool;
        assert_eq!(bool_ty.width(), 1);
        assert!(!bool_ty.is_signed());
        assert!(!bool_ty.is_arithmetic());
        assert_eq!(bool_ty.display_name(), "Bool");
        assert_eq!(format!("{bool_ty}"), "Bool");

        let bits_ty = ScalarType::Bits(8);
        assert_eq!(bits_ty.width(), 8);
        assert!(!bits_ty.is_signed());
        assert!(!bits_ty.is_arithmetic());
        assert_eq!(bits_ty.display_name(), "Bits<8>");
        assert_eq!(format!("{bits_ty}"), "Bits<8>");

        let uint_ty = ScalarType::UInt(12);
        assert_eq!(uint_ty.width(), 12);
        assert!(!uint_ty.is_signed());
        assert!(uint_ty.is_arithmetic());
        assert_eq!(uint_ty.display_name(), "UInt<12>");

        let sint_ty = ScalarType::SInt(16);
        assert_eq!(sint_ty.width(), 16);
        assert!(sint_ty.is_signed());
        assert!(sint_ty.is_arithmetic());
        assert_eq!(sint_ty.display_name(), "SInt<16>");

        let enum_ty = ScalarType::Enum {
            name: "FsmState".to_string(),
            width: 2,
        };
        assert_eq!(enum_ty.width(), 2);
        assert!(!enum_ty.is_signed());
        assert!(!enum_ty.is_arithmetic());
        assert_eq!(enum_ty.display_name(), "FsmState");
        assert_eq!(format!("{enum_ty}"), "FsmState");

        let r_scalar = ResolvedType::Scalar(sint_ty.clone());
        assert!(r_scalar.is_scalar());
        assert_eq!(r_scalar.as_scalar(), Some(&sint_ty));
        assert!(!r_scalar.is_bundle());

        let r_clk = ResolvedType::Clock;
        assert!(!r_clk.is_scalar());
        assert_eq!(r_clk.as_scalar(), None);

        assert_eq!(FlatPortType::Clock.width(), 1);
        assert!(!FlatPortType::Clock.is_signed());
        assert_eq!(
            FlatPortType::Reset(ResetKind {
                sync: false,
                active_high: false
            })
            .width(),
            1
        );
        assert!(FlatPortType::Scalar(ScalarType::SInt(8)).is_signed());
        assert_eq!(FlatPortType::Scalar(ScalarType::SInt(8)).width(), 8);
    }

    #[test]
    fn flatten_port_handshake_master_and_slave() {
        let hs = ResolvedType::Bundle(handshake_bundle(8));
        assert!(hs.is_bundle());

        let master = flatten_port("tx", PortDir::Master, &hs);
        assert_eq!(
            master,
            vec![
                FlatPortSpec {
                    name: "tx_valid".to_string(),
                    dir: FieldDir::Out,
                    ty: FlatPortType::Scalar(ScalarType::Bool),
                },
                FlatPortSpec {
                    name: "tx_ready".to_string(),
                    dir: FieldDir::In,
                    ty: FlatPortType::Scalar(ScalarType::Bool),
                },
                FlatPortSpec {
                    name: "tx_data".to_string(),
                    dir: FieldDir::Out,
                    ty: FlatPortType::Scalar(ScalarType::UInt(8)),
                },
            ]
        );

        let slave = flatten_port("rx", PortDir::Slave, &hs);
        assert_eq!(
            slave,
            vec![
                FlatPortSpec {
                    name: "rx_valid".to_string(),
                    dir: FieldDir::In,
                    ty: FlatPortType::Scalar(ScalarType::Bool),
                },
                FlatPortSpec {
                    name: "rx_ready".to_string(),
                    dir: FieldDir::Out,
                    ty: FlatPortType::Scalar(ScalarType::Bool),
                },
                FlatPortSpec {
                    name: "rx_data".to_string(),
                    dir: FieldDir::In,
                    ty: FlatPortType::Scalar(ScalarType::UInt(8)),
                },
            ]
        );
    }

    #[test]
    fn flatten_port_nested_bundle_with_double_flip() {
        // bundle Top { tx: master Handshake<8>, rx: slave Handshake<8>, tag: out Bits<4> }
        let top = ResolvedType::Bundle(ResolvedBundle {
            name: "Top".to_string(),
            fields: vec![
                BundleField {
                    name: "tx".to_string(),
                    dir: FieldDir::Out, // master
                    ty: ResolvedType::Bundle(handshake_bundle(8)),
                },
                BundleField {
                    name: "rx".to_string(),
                    dir: FieldDir::In, // slave
                    ty: ResolvedType::Bundle(handshake_bundle(8)),
                },
                BundleField {
                    name: "tag".to_string(),
                    dir: FieldDir::Out,
                    ty: ResolvedType::Scalar(ScalarType::Bits(4)),
                },
            ],
        });

        // Master Top: tx keeps Handshake dirs, rx flips Handshake dirs
        let as_master = flatten_port("bus", PortDir::Master, &top);
        assert_eq!(
            as_master
                .iter()
                .map(|p| (p.name.as_str(), p.dir))
                .collect::<Vec<_>>(),
            vec![
                ("bus_tx_valid", FieldDir::Out),
                ("bus_tx_ready", FieldDir::In),
                ("bus_tx_data", FieldDir::Out),
                ("bus_rx_valid", FieldDir::In),
                ("bus_rx_ready", FieldDir::Out),
                ("bus_rx_data", FieldDir::In),
                ("bus_tag", FieldDir::Out),
            ]
        );

        // Slave Top: tx flips, rx double-flips back to original Handshake dirs!
        let as_slave = flatten_port("bus", PortDir::Slave, &top);
        assert_eq!(
            as_slave
                .iter()
                .map(|p| (p.name.as_str(), p.dir))
                .collect::<Vec<_>>(),
            vec![
                ("bus_tx_valid", FieldDir::In),
                ("bus_tx_ready", FieldDir::Out),
                ("bus_tx_data", FieldDir::In),
                ("bus_rx_valid", FieldDir::Out),
                ("bus_rx_ready", FieldDir::In),
                ("bus_rx_data", FieldDir::Out),
                ("bus_tag", FieldDir::In),
            ]
        );

        // Double-flip through a Vec<Bundle> field inside a Bundle
        let multi = ResolvedType::Bundle(ResolvedBundle {
            name: "Multi".to_string(),
            fields: vec![BundleField {
                name: "chs".to_string(),
                dir: FieldDir::In, // slave Vec<Handshake<8>, 2>
                ty: ResolvedType::Vec {
                    elem: Box::new(ResolvedType::Bundle(handshake_bundle(8))),
                    len: 2,
                },
            }],
        });
        let multi_slave = flatten_port("m", PortDir::Slave, &multi);
        assert_eq!(
            multi_slave
                .iter()
                .map(|p| (p.name.as_str(), p.dir))
                .collect::<Vec<_>>(),
            vec![
                ("m_chs_0_valid", FieldDir::Out),
                ("m_chs_0_ready", FieldDir::In),
                ("m_chs_0_data", FieldDir::Out),
                ("m_chs_1_valid", FieldDir::Out),
                ("m_chs_1_ready", FieldDir::In),
                ("m_chs_1_data", FieldDir::Out),
            ]
        );
    }

    #[test]
    fn flatten_port_scalar_clock_and_reset() {
        let rst = ResetKind {
            sync: false,
            active_high: false,
        };
        assert_eq!(
            flatten_port("clk", PortDir::In, &ResolvedType::Clock),
            vec![FlatPortSpec {
                name: "clk".to_string(),
                dir: FieldDir::In,
                ty: FlatPortType::Clock,
            }]
        );
        assert_eq!(
            flatten_port("rst_n", PortDir::In, &ResolvedType::Reset(rst)),
            vec![FlatPortSpec {
                name: "rst_n".to_string(),
                dir: FieldDir::In,
                ty: FlatPortType::Reset(rst),
            }]
        );
        assert_eq!(
            flatten_port("en", PortDir::Out, &ResolvedType::Scalar(ScalarType::Bool)),
            vec![FlatPortSpec {
                name: "en".to_string(),
                dir: FieldDir::Out,
                ty: FlatPortType::Scalar(ScalarType::Bool),
            }]
        );
    }

    #[test]
    fn flatten_port_vec_of_scalar_and_vec_of_bundle() {
        let vec_scalar = ResolvedType::Vec {
            elem: Box::new(ResolvedType::Scalar(ScalarType::UInt(8))),
            len: 4,
        };
        let flat_scalar = flatten_port("data", PortDir::In, &vec_scalar);
        assert_eq!(
            flat_scalar,
            (0..4)
                .map(|i| FlatPortSpec {
                    name: format!("data_{i}"),
                    dir: FieldDir::In,
                    ty: FlatPortType::Scalar(ScalarType::UInt(8)),
                })
                .collect::<Vec<_>>()
        );

        let vec_hs = ResolvedType::Vec {
            elem: Box::new(ResolvedType::Bundle(handshake_bundle(8))),
            len: 2,
        };
        let flat_master = flatten_port("ch", PortDir::Master, &vec_hs);
        assert_eq!(
            flat_master
                .iter()
                .map(|p| (p.name.as_str(), p.dir))
                .collect::<Vec<_>>(),
            vec![
                ("ch_0_valid", FieldDir::Out),
                ("ch_0_ready", FieldDir::In),
                ("ch_0_data", FieldDir::Out),
                ("ch_1_valid", FieldDir::Out),
                ("ch_1_ready", FieldDir::In),
                ("ch_1_data", FieldDir::Out),
            ]
        );

        let flat_slave = flatten_port("ch", PortDir::Slave, &vec_hs);
        assert_eq!(
            flat_slave
                .iter()
                .map(|p| (p.name.as_str(), p.dir))
                .collect::<Vec<_>>(),
            vec![
                ("ch_0_valid", FieldDir::In),
                ("ch_0_ready", FieldDir::Out),
                ("ch_0_data", FieldDir::In),
                ("ch_1_valid", FieldDir::In),
                ("ch_1_ready", FieldDir::Out),
                ("ch_1_data", FieldDir::In),
            ]
        );
    }

    #[test]
    fn flatten_signal_type_preserves_scalar_vec_and_flattens_composites() {
        // Internal scalar Vec<UInt<8>, 16> stays as native Verilog-2001 2D array
        let mem_ty = ResolvedType::Vec {
            elem: Box::new(ResolvedType::Scalar(ScalarType::UInt(8))),
            len: 16,
        };
        assert_eq!(
            flatten_signal_type("mem", &mem_ty),
            vec![FlatSignalSpec {
                name: "mem".to_string(),
                ty: ScalarType::UInt(8),
                array_len: Some(16),
            }]
        );

        // Vec<Handshake<8>, 2> flattens to ch_0_valid..ch_1_data
        let vec_hs = ResolvedType::Vec {
            elem: Box::new(ResolvedType::Bundle(handshake_bundle(8))),
            len: 2,
        };
        assert_eq!(
            flatten_signal_type("ch", &vec_hs),
            vec![
                FlatSignalSpec {
                    name: "ch_0_valid".to_string(),
                    ty: ScalarType::Bool,
                    array_len: None,
                },
                FlatSignalSpec {
                    name: "ch_0_ready".to_string(),
                    ty: ScalarType::Bool,
                    array_len: None,
                },
                FlatSignalSpec {
                    name: "ch_0_data".to_string(),
                    ty: ScalarType::UInt(8),
                    array_len: None,
                },
                FlatSignalSpec {
                    name: "ch_1_valid".to_string(),
                    ty: ScalarType::Bool,
                    array_len: None,
                },
                FlatSignalSpec {
                    name: "ch_1_ready".to_string(),
                    ty: ScalarType::Bool,
                    array_len: None,
                },
                FlatSignalSpec {
                    name: "ch_1_data".to_string(),
                    ty: ScalarType::UInt(8),
                    array_len: None,
                },
            ]
        );

        // Nested Vec<Vec<UInt<8>, 4>, 2> flattens outer dim and keeps inner 1D array
        let nested_vec = ResolvedType::Vec {
            elem: Box::new(ResolvedType::Vec {
                elem: Box::new(ResolvedType::Scalar(ScalarType::UInt(8))),
                len: 4,
            }),
            len: 2,
        };
        assert_eq!(
            flatten_signal_type("mat", &nested_vec),
            vec![
                FlatSignalSpec {
                    name: "mat_0".to_string(),
                    ty: ScalarType::UInt(8),
                    array_len: Some(4),
                },
                FlatSignalSpec {
                    name: "mat_1".to_string(),
                    ty: ScalarType::UInt(8),
                    array_len: Some(4),
                },
            ]
        );

        // Zero-length Vec never emits array_len: Some(0)
        let empty_scalar_vec = ResolvedType::Vec {
            elem: Box::new(ResolvedType::Scalar(ScalarType::UInt(8))),
            len: 0,
        };
        assert!(flatten_signal_type("empty", &empty_scalar_vec).is_empty());

        let empty_bundle_vec = ResolvedType::Vec {
            elem: Box::new(ResolvedType::Bundle(handshake_bundle(8))),
            len: 0,
        };
        assert!(flatten_signal_type("empty_b", &empty_bundle_vec).is_empty());

        // Clock / Reset produce empty vec
        assert!(flatten_signal_type("clk", &ResolvedType::Clock).is_empty());
        assert!(flatten_signal_type(
            "rst",
            &ResolvedType::Reset(ResetKind {
                sync: true,
                active_high: true
            })
        )
        .is_empty());
    }

    #[test]
    fn contains_clock_or_reset_checks_recursively() {
        let rst = ResolvedType::Reset(ResetKind {
            sync: false,
            active_high: false,
        });
        assert!(!ResolvedType::Scalar(ScalarType::UInt(8)).contains_clock_or_reset());
        assert!(ResolvedType::Clock.contains_clock_or_reset());
        assert!(rst.contains_clock_or_reset());

        let plain_hs = ResolvedType::Bundle(handshake_bundle(8));
        assert!(!plain_hs.contains_clock_or_reset());

        let bundle_with_clk = ResolvedType::Bundle(ResolvedBundle {
            name: "SysBus".to_string(),
            fields: vec![
                BundleField {
                    name: "hs".to_string(),
                    dir: FieldDir::Out,
                    ty: plain_hs,
                },
                BundleField {
                    name: "clk".to_string(),
                    dir: FieldDir::In,
                    ty: ResolvedType::Clock,
                },
            ],
        });
        assert!(bundle_with_clk.contains_clock_or_reset());

        let vec_with_rst = ResolvedType::Vec {
            elem: Box::new(ResolvedType::Bundle(ResolvedBundle {
                name: "RstWrap".to_string(),
                fields: vec![BundleField {
                    name: "rst_n".to_string(),
                    dir: FieldDir::In,
                    ty: rst,
                }],
            })),
            len: 2,
        };
        assert!(vec_with_rst.contains_clock_or_reset());

        let vec_scalar = ResolvedType::Vec {
            elem: Box::new(ResolvedType::Scalar(ScalarType::Bool)),
            len: 4,
        };
        assert!(!vec_scalar.contains_clock_or_reset());
    }
}
