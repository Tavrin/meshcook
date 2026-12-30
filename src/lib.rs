//! Turning 3D models into game-ready glTF.
//!
//! This crate is the inside of the `meshcook` command. [`commands`] holds
//! what the command line and the MCP server offer; the other modules do the
//! work on a [`gltf_kit::Asset`].

pub mod bake;
pub mod collider;
pub mod commands;
mod damage;
pub mod dds;
mod edit;
pub mod error;
pub mod geometry;
pub mod hull;
pub mod import;
pub mod ktx;
mod leave;
pub mod lod;
pub mod mcp;
pub mod quantize;
pub mod repair;
pub mod scene;
pub mod stats;
pub mod surface;
pub mod texture;
pub mod unwrap;
pub mod usdz;
