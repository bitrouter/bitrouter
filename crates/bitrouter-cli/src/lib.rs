//! Composable gateway API commands. Hosts own argv, environment, runtime and exit.
#![doc = include_str!("../README.md")]

pub mod command;
pub mod error;
pub mod execute;
pub mod target;
