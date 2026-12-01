//! Workflow files: the model, the YAML reader, matrix expansion and the
//! checks that need no runner.

mod check;
mod matrix;
mod model;
mod parse;

pub use check::check;
pub use matrix::{combination_name, expand as expand_matrix};
pub use model::{Defaults, Diagnostic, Job, Step, Strategy, Workflow};
pub use parse::{discover, load, load_yaml, parse_action_steps, parse_str, yaml_to_value};
