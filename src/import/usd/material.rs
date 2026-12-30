//! Materials: `UsdPreviewSurface` in full, of others what is plain to see.

use std::collections::HashSet;
use std::rc::Rc;

use glam::{DAffine2, DVec2, DVec3};
use gltf_kit::{Image, Index, Material, PbrMetallicRoughness, Sampler, Texture, TextureInfo};
use image::{DynamicImage, GrayImage, RgbaImage};
use openusd::sdf;
use openusd::usd::{Attribute, Prim};
use openusd::vt::Value;
use serde_json::json;

use super::{label, source, values, Import};
use crate::error::Result;
use crate::import::linear;
use crate::texture;

/// A material and what it reads from the surface it is on.
pub(super) struct Look {
    pub material: Index<Material>,
    /// The names of the coordinates behind `texCoord` 0, 1 and so on.
    pub coordinates: Vec<String>,
    /// The colours at the vertices that tint it.
    pub color: Option<String>,
    /// Whether the opacity at the vertices counts.
    pub fades: bool,
}

/// A texture as a shader reads it.
#[derive(Clone)]
struct Map {
    /// Where the file is; the same for the same picture.
    place: String,
    /// The name of the file.
    name: String,
    bytes: Rc<Vec<u8>>,
    /// The output that is used: `rgb`, `r`, `g`, `b` or `a`.
    output: String,
    scale: [f64; 4],
    bias: [f64; 4],
    /// `raw`, `sRGB` or `auto`.
    space: String,
    coordinates: String,
    transform: Option<serde_json::Value>,
    wrap: [Option<u32>; 2],
}

/// What feeds an input of a shader.
enum Input {
    Nothing,
    Value(Vec<f64>),
    Map(Box<Map>),
    /// Values at the vertices.
    Vertices(String),
}

/// The end of a chain of connections.
enum End {
    Value(Value),
    Shader(Prim, String),
}

/// How a shader names what a material is made of.
struct Names {
    base: &'static [&'static str],
    weight: &'static [&'static str],
    metal: &'static [&'static str],
    rough: &'static [&'static str],
    opacity: &'static [&'static str],
    glow: &'static [&'static str],
    glow_weight: &'static [&'static str],
    normal: &'static [&'static str],
    occlusion: &'static [&'static str],
}

const PREVIEW: Names = Names {
    base: &["diffuseColor"],
    weight: &[],
    metal: &["metallic"],
    rough: &["roughness"],
    opacity: &["opacity"],
    glow: &["emissiveColor"],
    glow_weight: &[],
    normal: &["normal"],
    occlusion: &["occlusion"],
};

/// MaterialX Standard Surface, OpenPBR and glTF, Omniverse and others.
const OTHERS: Names = Names {
    base: &[
        "base_color",
        "baseColor",
        "diffuseColor",
        "diffuse_color",
        "diffuse_texture",
        "diffuse_color_constant",
        "base_color_texture",
        "color",
    ],
    weight: &["base", "base_weight"],
    metal: &[
        "metalness",
        "base_metalness",
        "metallic",
        "metallic_texture",
        "metallic_constant",
        "metallic_factor",
    ],
    rough: &[
        "specular_roughness",
        "roughness",
        "reflectionroughness_texture",
        "reflection_roughness_constant",
        "roughness_factor",
    ],
    opacity: &["opacity", "geometry_opacity", "opacity_constant", "alpha"],
    glow: &[
        "emission_color",
        "emissiveColor",
        "emissive_color",
        "emissive",
    ],
    glow_weight: &["emission", "emission_luminance"],
    normal: &["normal", "geometry_normal", "normalmap_texture"],
    occlusion: &["occlusion", "ao_texture"],
};

impl Import<'_> {
    /// The look of the material at `path`.
    pub(super) fn material(&mut self, path: &sdf::Path, both: bool) -> Result<Option<usize>> {
        let Ok(prim) = self.stage.prim(path.clone()) else {
            return Ok(None);
        };
        if !prim.is_defined()? {
            self.context.note(format!(
                "the material {} is missing",
                path.name().unwrap_or_default()
            ));
            return Ok(None);
        }
        let key = (source(&prim), both);
        if let Some(known) = self.materials.get(&key) {
            return Ok(Some(*known));
        }
        self.context.spend(4096)?;
        let (shader, preview) = self.shader(&prim);
        let mut look = Look {
            material: Index::new(0),
            coordinates: Vec::new(),
            color: None,
            fades: false,
        };
        let mut out = match shader {
            Some(shader) => {
                let names = if preview { PREVIEW } else { OTHERS };
                if !preview {
                    let what = "materials are of a kind of their own: only plain values and \
                                textures were read";
                    self.count(what, &prim);
                }
                self.surface_of(&shader, &names, preview, &mut look)?
            }
            None => {
                self.count("materials without a known surface became plain", &prim);
                plain([0.8, 0.8, 0.8, 1.0])
            }
        };
        out.name = label(&prim);
        out.double_sided = both.then_some(true);
        look.material = self.context.asset.document.push(out);
        self.looks.push(look);
        self.materials.insert(key, self.looks.len() - 1);
        Ok(Some(self.looks.len() - 1))
    }

    /// A look that is a colour alone.
    pub(super) fn paint(&mut self, color: [f32; 4], both: bool, clear: bool) -> usize {
        let key = (color.map(f32::to_bits), both, clear);
        if let Some(known) = self.paints.get(&key) {
            return *known;
        }
        let mut out = plain(color.map(|v| f64::from(v).clamp(0.0, 1.0)));
        out.double_sided = both.then_some(true);
        if clear || color[3] < 1.0 {
            out.alpha_mode = Some("BLEND".into());
        }
        let material = self.context.asset.document.push(out);
        self.looks.push(Look {
            material,
            coordinates: Vec::new(),
            color: Some("displayColor".into()),
            fades: true,
        });
        self.paints.insert(key, self.looks.len() - 1);
        self.looks.len() - 1
    }

    /// The surface shader of a material, and whether it is a preview surface.
    fn shader(&self, material: &Prim) -> (Option<Prim>, bool) {
        let names = material.authored_property_names().unwrap_or_default();
        let mut outputs = vec!["outputs:surface"];
        outputs.extend(
            names
                .iter()
                .map(|name| name.as_str())
                .filter(|name| name.starts_with("outputs:") && name.ends_with(":surface")),
        );
        let mut other = None;
        for output in outputs {
            let Some(End::Shader(shader, _)) = end(self.stage, &material.attribute(output), 32)
            else {
                continue;
            };
            let id = values::word(&shader, "info:id").unwrap_or_default();
            if id == "UsdPreviewSurface" {
                return (Some(shader), true);
            }
            other.get_or_insert(shader);
        }
        (other, false)
    }

    /// What feeds the first of the named inputs that is there.
    fn input(&mut self, shader: &Prim, names: &[&str]) -> Result<Input> {
        for name in names {
            let attribute = shader.attribute(format!("inputs:{name}"));
            match self.follow(&attribute, 16, &mut HashSet::new())? {
                Input::Nothing => {}
                found => return Ok(found),
            }
        }
        Ok(Input::Nothing)
    }

    /// Where the value of an input comes from; `seen` are the inputs that
    /// were tried on the way.
    fn follow(
        &mut self,
        attribute: &Attribute,
        depth: u32,
        seen: &mut HashSet<String>,
    ) -> Result<Input> {
        if !seen.insert(attribute.path().to_string()) {
            return Ok(Input::Nothing);
        }
        let (shader, output) = match end(self.stage, attribute, 32) {
            None => return Ok(Input::Nothing),
            Some(End::Value(value)) => {
                if matches!(value, Value::AssetPath(_)) {
                    let map = self.map(&attribute.prim(), attribute, "rgb")?;
                    return Ok(map.map_or(Input::Nothing, Input::Map));
                }
                return Ok(values::numbers(&value).map_or(Input::Nothing, Input::Value));
            }
            Some(End::Shader(shader, output)) => (shader, output),
        };
        let id = values::word(&shader, "info:id").unwrap_or_default();
        if id.starts_with("UsdPrimvarReader") || id.starts_with("ND_geompropvalue") {
            let name = ["inputs:varname", "inputs:geomprop"].iter();
            let name = name.filter_map(|name| end(self.stage, &shader.attribute(*name), 32));
            for name in name {
                if let End::Value(value) = name {
                    if let Some(name) = values::first_word(&value) {
                        return Ok(Input::Vertices(name));
                    }
                }
            }
            return Ok(Input::Nothing);
        }
        let file = shader.attribute("inputs:file");
        if end(self.stage, &file, 32).is_some() {
            let map = self.map(&shader, &file, &output)?;
            if map.is_some() || id == "UsdUVTexture" {
                // Without its picture a texture shows this value.
                let rest = || values::of(&shader, "inputs:fallback");
                return Ok(match map {
                    Some(map) => Input::Map(map),
                    None => rest()
                        .and_then(|value| values::numbers(&value))
                        .map_or(Input::Nothing, Input::Value),
                });
            }
        }
        if depth > 0 {
            for name in ["in", "in1", "input", "fg", "value"] {
                let next = shader.attribute(format!("inputs:{name}"));
                match self.follow(&next, depth - 1, seen)? {
                    Input::Nothing => {}
                    found => return Ok(found),
                }
            }
        }
        Ok(Input::Nothing)
    }

    /// Reads a texture node, or `None` when its picture is missing.
    fn map(&mut self, node: &Prim, file: &Attribute, output: &str) -> Result<Option<Box<Map>>> {
        let Some(End::Value(Value::AssetPath(path))) = end(self.stage, file, 32) else {
            return Ok(None);
        };
        let written = path.authored_path.clone();
        if written.is_empty() {
            return Ok(None);
        }
        let mut place = path.resolved_path().unwrap_or_default().to_owned();
        let mut search = written.clone();
        if written.contains("<UDIM>") {
            let what = "textures of many tiles: only the first tile was read";
            self.count(what, node);
            place = place.replace("<UDIM>", "1001");
            search = written.replace("<UDIM>", "1001");
        }
        let short = search.trim_end_matches(']').rsplit(['/', '\\', '[']);
        let name = short.clone().next().unwrap_or(&search).to_owned();
        let key = if place.is_empty() {
            search.clone()
        } else {
            place.clone()
        };
        let bytes = match self.pictures.get(&key) {
            Some(known) => known.clone(),
            None => {
                let mut read = (!place.is_empty()).then(|| self.files.read(&place).ok());
                if read.as_ref().is_none_or(Option::is_none) {
                    // Old paths often belong to another computer.
                    let found = self.context.find(&search);
                    read = Some(found.and_then(|path| {
                        let path = std::path::absolute(path).ok()?;
                        self.files.read(&path.to_string_lossy()).ok()
                    }));
                }
                let bytes = read.flatten().map(|bytes| Rc::new(bytes.to_vec()));
                if bytes.is_none() {
                    self.context.note(format!("the texture {name} is missing"));
                }
                self.pictures.insert(key.clone(), bytes.clone());
                bytes
            }
        };
        let Some(bytes) = bytes else {
            return Ok(None);
        };
        // The picture must be one before a material counts on it.
        if let Err(error) = texture::size(&bytes) {
            self.context
                .note(format!("the texture {name} cannot be read: {error}"));
            self.pictures.insert(key, None);
            return Ok(None);
        }

        let four = |name: &str, usual: f64| {
            let value = values::of(node, name).and_then(|v| values::vector::<4>(&v));
            let value = value.filter(|v| v.iter().all(|v| v.is_finite()));
            value.unwrap_or([usual; 4])
        };
        let mut map = Map {
            place: key,
            name,
            bytes,
            output: match output {
                "r" | "g" | "b" | "a" => output.to_owned(),
                _ => "rgb".to_owned(),
            },
            scale: four("inputs:scale", 1.0),
            bias: four("inputs:bias", 0.0),
            space: values::word(node, "inputs:sourceColorSpace").unwrap_or_else(|| "auto".into()),
            coordinates: "st".to_owned(),
            transform: None,
            wrap: ["inputs:wrapS", "inputs:wrapT"].map(|name| {
                match values::word(node, name).as_deref() {
                    Some("black" | "clamp") => Some(33071),
                    Some("mirror") => Some(33648),
                    _ => None,
                }
            }),
        };
        if ["inputs:wrapS", "inputs:wrapT"]
            .iter()
            .any(|name| values::word(node, name).as_deref() == Some("black"))
        {
            let what = "textures are black outside of their picture, where glTF repeats its edge";
            self.count(what, node);
        }
        self.coordinates(node, &mut map);
        Ok(Some(Box::new(map)))
    }

    /// Where a texture node takes its coordinates from.
    fn coordinates(&mut self, node: &Prim, map: &mut Map) {
        let mut next = ["inputs:st", "inputs:texcoord"]
            .iter()
            .find_map(|name| end(self.stage, &node.attribute(*name), 32));
        let mut transforms = 0;
        for _ in 0..8 {
            let Some(End::Shader(shader, _)) = next else {
                return;
            };
            let id = values::word(&shader, "info:id").unwrap_or_default();
            if id == "UsdTransform2d" {
                let two = |name: &str, usual: f64| {
                    let value = values::of(&shader, name).and_then(|v| values::vector::<2>(&v));
                    let value = value.filter(|v| v.iter().all(|v| v.is_finite()));
                    value.unwrap_or([usual; 2])
                };
                let turn = values::of(&shader, "inputs:rotation");
                let turn = turn.and_then(|v| values::number(&v)).unwrap_or(0.0);
                let turn = turn.to_radians();
                let size = two("inputs:scale", 1.0);
                let shift = two("inputs:translation", 0.0);
                transforms += 1;
                if transforms > 1 {
                    self.count(
                        "textures are moved twice, the first move was left out",
                        node,
                    );
                } else {
                    map.transform = Some(turned(turn, size, shift));
                }
                next = end(self.stage, &shader.attribute("inputs:in"), 32);
                continue;
            }
            for name in ["inputs:varname", "inputs:geomprop"] {
                if let Some(End::Value(value)) = end(self.stage, &shader.attribute(name), 32) {
                    if let Some(name) = values::first_word(&value) {
                        map.coordinates = name;
                    }
                }
            }
            return;
        }
    }

    fn surface_of(
        &mut self,
        shader: &Prim,
        names: &Names,
        preview: bool,
        look: &mut Look,
    ) -> Result<Material> {
        let number = |name: &str, usual: f64| {
            let value = values::of(shader, &format!("inputs:{name}"));
            let value = value.and_then(|value| values::number(&value));
            value.filter(|value| value.is_finite()).unwrap_or(usual)
        };
        let mut out = plain([0.18, 0.18, 0.18, 1.0]);
        let mut surface = out.pbr_metallic_roughness.take().unwrap_or_default();
        let mut color = [if preview { 0.18 } else { 0.8 }; 3];

        // Colour and opacity share a picture.
        let base = self.input(shader, names.base)?;
        let opacity = self.input(shader, names.opacity)?;
        let limit = if preview {
            number("opacityThreshold", 0.0)
        } else {
            0.0
        };
        let mut alpha = 1.0;
        let mut clear = false;
        let mut base_map = None;
        match base {
            Input::Nothing => {}
            Input::Value(value) => color = three(&value),
            Input::Vertices(name) => {
                look.color = Some(name);
                color = [1.0; 3];
            }
            Input::Map(map) => {
                color = [1.0; 3];
                base_map = Some(map);
            }
        }
        let mut opacity_map = None;
        match opacity {
            Input::Nothing => {}
            Input::Value(value) => {
                alpha = value.first().copied().unwrap_or(1.0).clamp(0.0, 1.0);
                clear = alpha < 1.0;
            }
            Input::Vertices(_) => {
                look.fades = true;
                clear = true;
            }
            Input::Map(map) => {
                clear = true;
                opacity_map = Some(map);
            }
        }
        if let Some(map) = &base_map {
            let direct = map.is_color()
                && opacity_map.as_ref().is_none_or(|opacity| {
                    opacity.place == map.place
                        && opacity.lies_like(map)
                        && opacity.output == "a"
                        && opacity.scale[3] == 1.0
                        && opacity.bias[3] == 0.0
                });
            let (image, map) = if direct {
                for (color, scale) in color.iter_mut().zip(map.scale) {
                    *color = scale.clamp(0.0, 1.0);
                }
                // The opacity of the picture counts only where USD says so.
                let image = match opacity_map.is_none() && (clear || limit > 0.0) {
                    true => self.solid(map)?,
                    false => self.whole(map)?,
                };
                (image, &**map)
            } else {
                self.faded(map, opacity_map.as_deref(), shader)?
            };
            surface.base_color_texture = Some(self.info(image, map, look));
        } else if let Some(map) = &opacity_map {
            let image = self.colored_image(None, Some((map, DAffine2::IDENTITY)), None)?;
            surface.base_color_texture = Some(self.info(image, map, look));
        }
        let weight = match self.input(shader, names.weight)? {
            Input::Value(value) => value.first().copied().unwrap_or(1.0),
            _ => 1.0,
        };
        let color = color.map(|v| (v * weight).clamp(0.0, 1.0));
        surface.base_color_factor = Some([color[0], color[1], color[2], alpha]);
        if limit > 0.0 {
            out.alpha_mode = Some("MASK".into());
            out.alpha_cutoff = Some(limit.min(1.0));
        } else if clear {
            out.alpha_mode = Some("BLEND".into());
        }

        let specular = preview && number("useSpecularWorkflow", 0.0) != 0.0;
        if specular {
            surface.metallic_factor = Some(0.0);
            let textured = base_map.is_some() || opacity_map.is_some();
            self.specular(shader, &mut out, &mut surface, textured, look)?;
        }
        let metal = match specular {
            true => Input::Nothing,
            false => self.input(shader, names.metal)?,
        };
        let rough = self.input(shader, names.rough)?;
        self.metal_and_rough(metal, rough, &mut surface, look, shader)?;

        if let Input::Map(map) = self.input(shader, names.normal)? {
            let (image, strength) = self.bumps(&map)?;
            let mut info = self.info(image, &map, look);
            info.scale = (strength != 1.0).then_some(strength);
            out.normal_texture = Some(info);
        }
        if let Input::Map(map) = self.input(shader, names.occlusion)? {
            let plain = matches!(&*map.output, "r" | "rgb")
                && map.scale[0] == 1.0
                && map.bias[0] == 0.0
                && map.space != "sRGB";
            let image = if plain {
                self.whole(&map)?
            } else {
                let gray = self.gray(&map)?;
                let key = format!("occlusion {}", map.key());
                self.kept(&key, &map.name, DynamicImage::ImageLuma8(gray))?
            };
            out.occlusion_texture = Some(self.info(image, &map, look));
        }

        let mut glow = [0.0; 3];
        match self.input(shader, names.glow)? {
            Input::Value(value) => glow = three(&value),
            Input::Map(map) => {
                let image = if map.is_color() {
                    glow = [map.scale[0], map.scale[1], map.scale[2]];
                    self.whole(&map)?
                } else {
                    glow = [1.0; 3];
                    self.colored_image(Some((&map, DAffine2::IDENTITY)), None, None)?
                };
                out.emissive_texture = Some(self.info(image, &map, look));
            }
            _ => {}
        }
        if !preview {
            let weight = match self.input(shader, names.glow_weight)? {
                Input::Value(value) => value.first().copied().unwrap_or(0.0),
                _ => f64::from(u8::from(out.emissive_texture.is_some())),
            };
            glow = glow.map(|v| v * weight);
        }
        let glow = glow.map(|v| if v.is_finite() { v.max(0.0) } else { 0.0 });
        let strongest = glow.into_iter().fold(0.0, f64::max);
        if strongest > 0.0 {
            out.emissive_factor = Some(glow.map(|v| v / strongest.max(1.0)));
            if strongest > 1.0 {
                let strength = json!({ "emissiveStrength": strongest });
                self.extend(&mut out, "KHR_materials_emissive_strength", strength);
            }
        }
        if preview {
            let ior = number("ior", 1.5);
            if ior != 1.5 && ior >= 1.0 {
                self.extend(&mut out, "KHR_materials_ior", json!({ "ior": ior }));
            }
            let coat = number("clearcoat", 0.0).clamp(0.0, 1.0);
            if coat > 0.0 {
                let rough = number("clearcoatRoughness", 0.01).clamp(0.0, 1.0);
                let coat = json!({ "clearcoatFactor": coat, "clearcoatRoughnessFactor": rough });
                self.extend(&mut out, "KHR_materials_clearcoat", coat);
            }
            for name in ["displacement", "clearcoat", "clearcoatRoughness"] {
                let attribute = shader.attribute(format!("inputs:{name}"));
                let linked = attribute.connections().is_ok_and(|list| !list.is_empty());
                if linked || (name == "displacement" && number(name, 0.0) != 0.0) {
                    self.count(format!("materials have {name}, which was left out"), shader);
                }
            }
        }
        out.pbr_metallic_roughness = Some(surface);
        Ok(out)
    }

    fn extend(&mut self, material: &mut Material, name: &str, value: serde_json::Value) {
        material.extensions.insert(name.into(), value);
        self.context.asset.document.use_extension(name, false);
    }

    /// The workflow with a specular colour. Strong ones are metals; the
    /// others fit the extension for specular colours.
    fn specular(
        &mut self,
        shader: &Prim,
        out: &mut Material,
        surface: &mut PbrMetallicRoughness,
        textured: bool,
        look: &mut Look,
    ) -> Result<()> {
        // What reflects without a tint at the usual index of refraction.
        const USUAL: f64 = 0.04;
        let mut factor = [0.0; 3];
        let mut info = None;
        match self.input(shader, &["specularColor"])? {
            Input::Value(value) => factor = three(&value),
            Input::Map(map) => {
                factor = [1.0; 3];
                let image = if map.is_color() {
                    factor = [map.scale[0], map.scale[1], map.scale[2]];
                    self.whole(&map)?
                } else {
                    self.colored_image(Some((&map, DAffine2::IDENTITY)), None, None)?
                };
                info = Some(self.info(image, &map, look));
            }
            _ => {}
        }
        let factor = factor.map(|v| v.max(0.0));
        let base = surface.base_color_factor.unwrap_or([0.0; 4]);
        let strong = factor.iter().fold(0.0, |a: f64, b| a.max(*b));
        let dark = !textured && base[..3].iter().all(|v| *v < 0.05);
        if info.is_none() && strong > 0.2 && dark {
            let [r, g, b] = factor.map(|v| v.min(1.0));
            surface.base_color_factor = Some([r, g, b, base[3]]);
            surface.metallic_factor = Some(1.0);
            return Ok(());
        }
        let mut value = json!({ "specularColorFactor": factor.map(|v| v / USUAL) });
        if let Some(info) = info {
            value["specularColorTexture"] = serde_json::to_value(info)?;
        }
        self.extend(out, "KHR_materials_specular", value);
        Ok(())
    }

    /// Roughness and metalness are one picture in glTF.
    fn metal_and_rough(
        &mut self,
        metal: Input,
        rough: Input,
        surface: &mut PbrMetallicRoughness,
        look: &mut Look,
        shader: &Prim,
    ) -> Result<()> {
        let split = |input: Input, usual: f64| match input {
            Input::Map(map) => (1.0, Some(map)),
            Input::Value(value) => {
                let value = value.first().copied().filter(|v| v.is_finite());
                (value.unwrap_or(usual).clamp(0.0, 1.0), None)
            }
            _ => (usual, None),
        };
        let usual = surface.metallic_factor.unwrap_or(0.0);
        let (mut metal, metal_map) = split(metal, usual);
        let (mut rough, rough_map) = split(rough, 0.5);
        if let Some(main) = rough_map.as_ref().or(metal_map.as_ref()) {
            let fits = |map: &Option<Box<Map>>, output: &str, at: usize| match map {
                Some(map) => {
                    map.place == main.place
                        && map.output == output
                        && map.bias[at] == 0.0
                        && (0.0..=1.0).contains(&map.scale[at])
                        && map.space != "sRGB"
                }
                None => true,
            };
            let direct = fits(&rough_map, "g", 1)
                && fits(&metal_map, "b", 2)
                // The channel that is not used must not matter.
                && (metal_map.is_some() || metal == 0.0)
                && rough_map.is_some();
            if let (Some(a), Some(b)) = (&rough_map, &metal_map) {
                if !a.lies_like(b) {
                    let what = "the textures of roughness and metalness lie differently; the \
                                metalness follows the roughness";
                    self.count(what, shader);
                }
            }
            let image = if direct {
                rough = rough_map.as_ref().map_or(rough, |map| map.scale[1]);
                metal = metal_map.as_ref().map_or(metal, |map| map.scale[2]);
                self.whole(main)?
            } else {
                let key = |map: &Option<Box<Map>>| map.as_ref().map(|map| map.key());
                let key = format!("packed {:?} {:?}", key(&rough_map), key(&metal_map));
                match self.images.get(&key) {
                    Some(known) => *known,
                    None => {
                        let mut read = |map: &Option<Box<Map>>| -> Result<Option<Vec<u8>>> {
                            let gray = map.as_ref().map(|map| self.gray(map)).transpose()?;
                            gray.map(|gray| texture::png(&DynamicImage::ImageLuma8(gray)))
                                .transpose()
                        };
                        let (r, m) = (read(&rough_map)?, read(&metal_map)?);
                        let packed =
                            texture::pack_roughness_metalness(r.as_deref(), false, m.as_deref())?;
                        let name = format!("{} packed", main.name);
                        let image = self.context.add_image(&name, packed)?;
                        self.images.insert(key, image);
                        image
                    }
                }
            };
            surface.metallic_roughness_texture = Some(self.info(image, main, look));
        }
        surface.metallic_factor = Some(metal);
        surface.roughness_factor = Some(rough);
        Ok(())
    }

    /// The picture as it is in the file.
    fn whole(&mut self, map: &Map) -> Result<Index<Image>> {
        if let Some(known) = self.images.get(&map.place) {
            return Ok(*known);
        }
        let image = self.context.add_image(&map.name, map.bytes.to_vec())?;
        self.images.insert(map.place.clone(), image);
        Ok(image)
    }

    /// The picture without holes, whatever its fourth channel says.
    fn solid(&mut self, map: &Map) -> Result<Index<Image>> {
        let key = format!("solid {}", map.place);
        if let Some(known) = self.images.get(&key) {
            return Ok(*known);
        }
        let mut picture = self.decoded(&map.bytes)?;
        if picture.pixels().all(|pixel| pixel[3] == 255) {
            let image = self.whole(map)?;
            self.images.insert(key, image);
            return Ok(image);
        }
        picture.pixels_mut().for_each(|pixel| pixel[3] = 255);
        self.kept(&key, &map.name, DynamicImage::ImageRgba8(picture))
    }

    /// A picture of normals as glTF reads it, and its strength.
    fn bumps(&mut self, map: &Map) -> Result<(Index<Image>, f64)> {
        let [x, y, z, _] = map.scale;
        // Files without a bias mean the usual one.
        let usual = map.bias[..3] == [0.0; 3]
            || (0..3).all(|at| (map.bias[at] + map.scale[at] / 2.0).abs() < 0.01);
        let strengths = [x / z, y / z].map(|v| v as f32);
        let [across, up] = strengths;
        if usual && across.is_finite() && across.abs() == up.abs() {
            // One side alone that points the other way is up to the picture.
            let flips = [across < 0.0 && up > 0.0, across > 0.0 && up < 0.0];
            let strength = if flips[0] { up } else { across };
            // The number a person wrote, not the nearest one in half the bits.
            let strength = strength.to_string().parse().unwrap_or(1.0);
            if flips == [false; 2] {
                return Ok((self.whole(map)?, strength));
            }
            let key = format!("flipped {flips:?} {}", map.place);
            if let Some(known) = self.images.get(&key) {
                return Ok((*known, strength));
            }
            let mut picture = self.decoded(&map.bytes)?;
            for pixel in picture.pixels_mut() {
                for at in [0, 1].into_iter().filter(|at| flips[*at]) {
                    pixel[at] = 255 - pixel[at];
                }
            }
            let picture = DynamicImage::ImageRgba8(picture);
            return Ok((self.kept(&key, &map.name, picture)?, strength));
        }
        // Whatever else the numbers say goes into the picture.
        let key = format!("normals {}", map.key());
        if let Some(known) = self.images.get(&key) {
            return Ok((*known, 1.0));
        }
        let mut picture = self.decoded(&map.bytes)?;
        for pixel in picture.pixels_mut() {
            let side = |at: usize| f64::from(pixel[at]) / 255.0 * map.scale[at] + map.bias[at];
            let normal = DVec3::new(side(0), side(1), side(2)).normalize_or(DVec3::Z);
            let all = normal.to_array().map(|v| ((v + 1.0) * 127.5).round() as u8);
            pixel.0[..3].copy_from_slice(&all);
        }
        let picture = DynamicImage::ImageRgba8(picture);
        Ok((self.kept(&key, &map.name, picture)?, 1.0))
    }

    /// A colour picture with the opacity of another in it, and the map that
    /// says how the two lie on the surface.
    fn faded<'m>(
        &mut self,
        color: &'m Map,
        opacity: Option<&'m Map>,
        shader: &Prim,
    ) -> Result<(Index<Image>, &'m Map)> {
        let same = DAffine2::IDENTITY;
        let Some(opacity) = opacity else {
            let image = self.colored_image(Some((color, same)), None, None)?;
            return Ok((image, color));
        };
        let sizes = [texture::size(&color.bytes)?, texture::size(&opacity.bytes)?];
        // A single pixel looks the same wherever it lies.
        let single = sizes.map(|size| size == (1, 1));
        let lies = |place| {
            let (first, second) = match place {
                0 => (same, matrix(opacity) * matrix(color).inverse()),
                _ => (matrix(color) * matrix(opacity).inverse(), same),
            };
            (first, second)
        };
        // Whether the second picture ends where the first one does.
        let repeats = |to: &DAffine2| {
            let whole = |v: f64| (v - v.round()).abs() < 1e-6;
            to.is_finite()
                && color.wrap == opacity.wrap
                && (to.abs_diff_eq(same, 1e-6)
                    || (color.wrap == [None, None]
                        && to.matrix2.to_cols_array().map(whole) == [true; 4]))
        };
        let (main, first, second) = if single[0] && !single[1] {
            (opacity, same, same)
        } else if single[1] {
            (color, same, same)
        } else if color.coordinates != opacity.coordinates {
            let what = "colour and opacity use different texture coordinates; the opacity \
                        follows those of the colour";
            self.count(what, shader);
            (color, same, same)
        } else if repeats(&lies(0).1) {
            (color, same, lies(0).1)
        } else if repeats(&lies(1).0) {
            (opacity, lies(1).0, same)
        } else {
            let what = "the pictures of colour and opacity repeat differently, which shows \
                        outside of the first tile";
            self.count(what, shader);
            let second = lies(0).1;
            (color, same, if second.is_finite() { second } else { same })
        };
        // The finer picture gives the size, but no more than what either has
        // or a large texture holds.
        let most = sizes.iter().fold(4096, |all, (w, h)| all.max(*w).max(*h));
        let side = |at: usize| {
            let own = [(sizes[0], first), (sizes[1], second)].map(|(size, to)| {
                let axis = [to.matrix2.x_axis, to.matrix2.y_axis][at];
                let size = DVec2::new(size.0.into(), size.1.into());
                (axis * size).abs().max_element().ceil()
            });
            own[0].max(own[1]).clamp(1.0, most.into()) as u32
        };
        let size = Some((side(0), side(1)));
        let image = self.colored_image(Some((color, first)), Some((opacity, second)), size)?;
        Ok((image, main))
    }

    /// Keeps a picture that was made out of others.
    fn kept(&mut self, key: &str, name: &str, picture: DynamicImage) -> Result<Index<Image>> {
        let image = self.context.add_image(name, texture::png(&picture)?)?;
        self.images.insert(key.to_owned(), image);
        Ok(image)
    }

    /// One channel of a picture with its scale and bias, as linear data.
    fn gray(&mut self, map: &Map) -> Result<GrayImage> {
        let picture = self.decoded(&map.bytes)?;
        let channel = ["r", "g", "b", "a"].iter().position(|c| *c == map.output);
        let channel = channel.unwrap_or(0);
        let light = map.space == "sRGB" && channel < 3;
        let table = table(|v| {
            let v = if light {
                f64::from(linear(v))
            } else {
                v.into()
            };
            v * map.scale[channel] + map.bias[channel]
        });
        Ok(GrayImage::from_fn(
            picture.width(),
            picture.height(),
            |x, y| image::Luma([table[usize::from(picture.get_pixel(x, y)[channel])]]),
        ))
    }

    /// Decodes a picture and counts its memory.
    fn decoded(&mut self, bytes: &[u8]) -> Result<RgbaImage> {
        let (width, height) = texture::size(bytes)?;
        self.context
            .spend((width as usize).saturating_mul(height as usize))?;
        Ok(texture::decode(bytes)?.to_rgba8())
    }

    /// A colour picture, white without `color`, with the opacity in it. Both
    /// come with the way from the new picture to them; `size` is that of the
    /// new one where it differs.
    fn colored_image(
        &mut self,
        color: Option<(&Map, DAffine2)>,
        opacity: Option<(&Map, DAffine2)>,
        size: Option<(u32, u32)>,
    ) -> Result<Index<Image>> {
        let key = |map: Option<(&Map, DAffine2)>| {
            let key = |(map, to): (&Map, DAffine2)| {
                format!("{} {:?} {:?}", map.key(), to.to_cols_array(), map.wrap)
            };
            map.map(key).unwrap_or_default()
        };
        let key = format!("{} with {} {size:?}", key(color), key(opacity));
        if let Some(known) = self.images.get(&key) {
            return Ok(*known);
        }
        let alpha = match opacity {
            Some((map, _)) => Some(self.gray(map)?),
            None => None,
        };
        let mut picture = match color {
            Some((map, _)) => {
                let mut picture = self.decoded(&map.bytes)?;
                let one = ["r", "g", "b", "a"].iter().position(|c| *c == map.output);
                let tables = [0, 1, 2].map(|channel| {
                    let from = one.unwrap_or(channel);
                    table(|v| {
                        // What is written must be light on a curve again.
                        let data = map.space == "raw" || from == 3;
                        let v = if data { v } else { linear(v) };
                        let v = f64::from(v) * map.scale[from] + map.bias[from];
                        curve(v)
                    })
                });
                for pixel in picture.pixels_mut() {
                    let from = pixel.0;
                    for (channel, table) in tables.iter().enumerate() {
                        pixel[channel] = table[usize::from(from[one.unwrap_or(channel)])];
                    }
                    pixel[3] = 255;
                }
                picture
            }
            None => {
                let (width, height) = alpha.as_ref().map_or((1, 1), GrayImage::dimensions);
                RgbaImage::from_pixel(width, height, image::Rgba([255; 4]))
            }
        };
        if let (Some((map, to)), Some(size)) = (color, size) {
            let known = to == DAffine2::IDENTITY && size == picture.dimensions();
            if !known {
                self.context
                    .spend((size.0 as usize).saturating_mul(size.1 as usize))?;
                picture = laid(&picture, size, to, map.wrap);
            }
        }
        if let (Some(alpha), Some((map, to))) = (alpha, opacity) {
            let size = picture.dimensions();
            let alpha = match to == DAffine2::IDENTITY && size == alpha.dimensions() {
                true => alpha,
                false => laid(&alpha, size, to, map.wrap),
            };
            for (pixel, alpha) in picture.pixels_mut().zip(alpha.pixels()) {
                pixel[3] = alpha[0];
            }
        }
        let name = color.or(opacity);
        let name = name.map_or("colour", |(map, _)| map.name.as_str());
        self.kept(&key, name, DynamicImage::ImageRgba8(picture))
    }

    /// The reference to an image from a material.
    fn info(&mut self, image: Index<Image>, map: &Map, look: &mut Look) -> TextureInfo {
        let set = match look.coordinates.iter().position(|c| *c == map.coordinates) {
            Some(set) => set,
            None => {
                look.coordinates.push(map.coordinates.clone());
                look.coordinates.len() - 1
            }
        };
        let doc = &mut self.context.asset.document;
        let sampler = (map.wrap != [None, None]).then(|| {
            let wanted = Sampler {
                wrap_s: map.wrap[0],
                wrap_t: map.wrap[1],
                ..Sampler::default()
            };
            match doc.samplers.iter().position(|known| *known == wanted) {
                Some(index) => Index::new(index as u32),
                None => doc.push(wanted),
            }
        });
        let wanted = Texture {
            sampler,
            source: Some(image),
            ..Texture::default()
        };
        let index = *self
            .textures
            .entry((image, sampler))
            .or_insert_with(|| doc.push(wanted));
        let mut info = TextureInfo {
            index,
            tex_coord: (set > 0).then_some(set as u32),
            ..TextureInfo::default()
        };
        if let Some(transform) = &map.transform {
            doc.use_extension("KHR_texture_transform", false);
            info.extensions
                .insert("KHR_texture_transform".into(), transform.clone());
        }
        info
    }
}

impl Map {
    /// Whether the picture as it is shows the colour.
    fn is_color(&self) -> bool {
        self.output == "rgb"
            && self.space != "raw"
            && self.bias[..3] == [0.0; 3]
            && self.scale[..3].iter().all(|v| (0.0..=1.0).contains(v))
    }

    /// Whether both cover a surface in the same way.
    fn lies_like(&self, other: &Map) -> bool {
        (&self.coordinates, &self.transform, self.wrap)
            == (&other.coordinates, &other.transform, other.wrap)
    }

    /// Tells apart what the picture is turned into.
    fn key(&self) -> String {
        format!(
            "{} {} {:?} {:?} {}",
            self.place, self.output, self.scale, self.bias, self.space
        )
    }
}

/// Follows connections to the value or the shader that feeds an input.
fn end(stage: &openusd::usd::Stage, attribute: &Attribute, depth: u32) -> Option<End> {
    let next = attribute.connections().unwrap_or_default();
    let Some(next) = next.first().filter(|_| depth > 0) else {
        return values::first(attribute).map(End::Value);
    };
    let (path, name) = next.split_property()?;
    let prim = stage.prim(path).ok()?;
    if let (Some(output), "Shader") = (name.strip_prefix("outputs:"), &*super::kind(&prim)) {
        return Some(End::Shader(prim, output.to_owned()));
    }
    end(stage, &prim.attribute(name), depth - 1)
}

/// A transform of USD, whose v runs up, as one of glTF, whose v runs down.
fn turned(turn: f64, size: [f64; 2], shift: [f64; 2]) -> serde_json::Value {
    let (sin, cos) = turn.sin_cos();
    json!({
        "offset": [
            shift[0] - sin * size[1],
            1.0 - cos * size[1] - shift[1],
        ],
        "rotation": turn,
        "scale": size,
    })
}

/// The transform [`turned`] wrote, as a matrix.
fn matrix(map: &Map) -> DAffine2 {
    let Some(transform) = &map.transform else {
        return DAffine2::IDENTITY;
    };
    let number = |value: &serde_json::Value| value.as_f64().unwrap_or(0.0);
    let two = |name: &str| DVec2::new(number(&transform[name][0]), number(&transform[name][1]));
    let (sin, cos) = number(&transform["rotation"]).sin_cos();
    let size = two("scale");
    DAffine2::from_cols(
        DVec2::new(cos, -sin) * size.x,
        DVec2::new(sin, cos) * size.y,
        two("offset"),
    )
}

/// A picture as seen through a transform, between its pixels a mix of them.
fn laid<P: image::Pixel<Subpixel = u8>>(
    picture: &image::ImageBuffer<P, Vec<u8>>,
    size: (u32, u32),
    to: DAffine2,
    wrap: [Option<u32>; 2],
) -> image::ImageBuffer<P, Vec<u8>> {
    let own = [picture.width(), picture.height()];
    let inside = |at: f64, axis: usize| -> u32 {
        let count = f64::from(own[axis]);
        let at = match wrap[axis] {
            Some(33071) => at,
            Some(_) => {
                let at = at.rem_euclid(count * 2.0);
                at.min(count * 2.0 - 1.0 - at)
            }
            None => at.rem_euclid(count),
        };
        at.clamp(0.0, count - 1.0) as u32
    };
    let full = DVec2::new(size.0.into(), size.1.into());
    image::ImageBuffer::from_fn(size.0, size.1, |x, y| {
        let at = to.transform_point2((DVec2::new(x.into(), y.into()) + 0.5) / full);
        let at = at * DVec2::new(own[0].into(), own[1].into()) - 0.5;
        let start = at.floor();
        let part = at - start;
        let columns = [inside(start.x, 0), inside(start.x + 1.0, 0)];
        let rows = [inside(start.y, 1), inside(start.y + 1.0, 1)];
        let mut out = *picture.get_pixel(columns[0], rows[0]);
        let corners = [(0, 0), (1, 0), (0, 1), (1, 1)].map(|(column, row)| {
            let across = if column == 0 { 1.0 - part.x } else { part.x };
            let down = if row == 0 { 1.0 - part.y } else { part.y };
            (picture.get_pixel(columns[column], rows[row]), across * down)
        });
        for (channel, value) in out.channels_mut().iter_mut().enumerate() {
            let mix = corners.iter();
            let mix = mix.map(|(pixel, part)| f64::from(pixel.channels()[channel]) * part);
            *value = mix.sum::<f64>().round() as u8;
        }
        out
    })
}

fn plain(color: [f64; 4]) -> Material {
    Material {
        pbr_metallic_roughness: Some(PbrMetallicRoughness {
            base_color_factor: Some(color),
            metallic_factor: Some(0.0),
            roughness_factor: Some(0.5),
            ..PbrMetallicRoughness::default()
        }),
        ..Material::default()
    }
}

/// A colour, or a number as grey.
fn three(value: &[f64]) -> [f64; 3] {
    let value = match value {
        [r, g, b, ..] => [*r, *g, *b],
        [v, ..] => [*v; 3],
        [] => [0.0; 3],
    };
    value.map(|v| if v.is_finite() { v } else { 0.0 })
}

/// What each value of a channel becomes.
fn table(change: impl Fn(f32) -> f64) -> [u8; 256] {
    std::array::from_fn(|v| (change(v as f32 / 255.0).clamp(0.0, 1.0) * 255.0).round() as u8)
}

/// Linear light as sRGB.
fn curve(value: f64) -> f64 {
    if value <= 0.003_130_8 {
        value * 12.92
    } else {
        1.055 * value.powf(1.0 / 2.4) - 0.055
    }
}
