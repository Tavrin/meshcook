//! What extensions say about a surface, and which surfaces of the original
//! can share a material of the result.

use glam::Vec3;
use gltf_kit::{Material, TextureInfo};
use serde_json::{Map as Object, Value};

use super::source::{finite, Kind as Reading, Map};

/// Materials of a result at most.
const MOST: usize = 8;

/// What light does without `KHR_materials_ior`.
pub(super) const IOR: f64 = 1.5;

/// The extensions read here.
pub(super) const KNOWN: [&str; 6] = [
    "KHR_materials_clearcoat",
    "KHR_materials_sheen",
    "KHR_materials_transmission",
    "KHR_materials_volume",
    "KHR_materials_ior",
    "KHR_materials_specular",
];

/// What tells the kinds of surfaces apart.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Features {
    pub blended: bool,
    /// Light passes through.
    pub glass: bool,
    pub coat: bool,
    pub sheen: bool,
    /// Highlights of another strength, colour or index of refraction.
    pub specular: bool,
}

impl Features {
    /// Whether something behind it shows.
    pub fn is_sheer(self) -> bool {
        self.blended || self.glass
    }

    /// Surfaces that let light through in different ways cannot be joined.
    fn class(self) -> (bool, bool) {
        (self.blended, self.glass && !self.blended)
    }

    fn list(self) -> [bool; 5] {
        [
            self.blended,
            self.glass,
            self.coat,
            self.sheen,
            self.specular,
        ]
    }

    fn distance(self, other: Self) -> usize {
        let pairs = self.list().into_iter().zip(other.list());
        pairs.filter(|(a, b)| a != b).count()
    }

    fn with(self, other: Self) -> Self {
        Self {
            blended: self.blended || other.blended,
            glass: self.glass || other.glass,
            coat: self.coat || other.coat,
            sheen: self.sheen || other.sheen,
            specular: self.specular || other.specular,
        }
    }

    /// The name of its material.
    pub fn name(self) -> String {
        let names = ["blended", "glass", "clear coat", "sheen", "specular"];
        let names = names.into_iter().zip(self.list());
        let names = names.filter(|(_, has)| *has).map(|(name, _)| name);
        let names: Vec<&str> = names.collect();
        match names.is_empty() {
            true => "baked".into(),
            false => format!("baked {}", names.join(" ")),
        }
    }
}

/// Values of extensions at a point.
#[derive(Debug, Clone, Copy)]
pub(super) struct Extras {
    /// Strength and roughness.
    pub coat: [f32; 2],
    /// Colour, as light, and roughness.
    pub sheen: [f32; 4],
    /// The share of light that passes, and the thickness in metres.
    pub glass: [f32; 2],
    /// Colour, as light, and strength.
    pub specular: [f32; 4],
}

/// The extensions of a material.
#[derive(Debug, Clone)]
pub(super) struct Finish {
    pub features: Features,
    values: Extras,
    coat_maps: [Option<Map>; 2],
    sheen_maps: [Option<Map>; 2],
    glass_maps: [Option<Map>; 2],
    /// Strength and colour.
    specular_maps: [Option<Map>; 2],
    pub ior: f64,
    pub absorption: Absorption,
}

/// How glass takes light away.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Absorption {
    pub color: [f64; 3],
    pub distance: Option<f64>,
}

impl Finish {
    /// Reads the extensions of a material. `lit` is false when nothing but
    /// its colour shows.
    pub fn new(
        material: &Material,
        blended: bool,
        lit: bool,
        map: &mut dyn FnMut(&TextureInfo, Reading) -> Option<Map>,
    ) -> Self {
        let none = Object::new();
        let of = |name: &str| {
            let extension = material.extensions.get(name).filter(|_| lit);
            extension.and_then(Value::as_object).unwrap_or(&none)
        };
        let number = |object: &Object<String, Value>, name: &str, other: f64| {
            object.get(name).and_then(Value::as_f64).unwrap_or(other)
        };
        let factor = |object: &Object<String, Value>, name, other| {
            finite(number(object, name, other) as f32)
        };
        let color = |object: &Object<String, Value>, name: &str, other: f64| {
            let list = object.get(name).and_then(Value::as_array);
            [0, 1, 2].map(|i| list.and_then(|l| l.get(i)?.as_f64()).unwrap_or(other))
        };
        let light = |color: [f64; 3]| color.map(|v| finite(v as f32));
        let [coat, sheen, glass, volume, ior, specular] = KNOWN.map(of);

        let strength = factor(coat, "clearcoatFactor", 0.0).min(1.0);
        let shine = light(color(sheen, "sheenColorFactor", 0.0)).map(|v| v.min(1.0));
        let passes = factor(glass, "transmissionFactor", 0.0).min(1.0);
        let highlight = factor(specular, "specularFactor", 1.0).min(1.0);
        let tint = light(color(specular, "specularColorFactor", 1.0));
        let ior = Some(number(ior, "ior", IOR)).filter(|ior| *ior == 0.0 || *ior >= 1.0);
        let ior = ior.unwrap_or(IOR);
        let mut texture = |object: &Object<String, Value>, name: &str, used: bool, kind| {
            let info = object.get(name).filter(|_| used)?.clone();
            map(&serde_json::from_value(info).ok()?, kind)
        };
        let data = Reading::Data;
        let shines = shine != [0.0; 3];
        let specular_maps = [
            texture(specular, "specularTexture", highlight > 0.0, data),
            texture(specular, "specularColorTexture", true, Reading::Color),
        ];
        let features = Features {
            blended,
            glass: passes > 0.0,
            coat: strength > 0.0,
            sheen: shines,
            // Known below.
            specular: false,
        };
        let thickness = match features.glass {
            true => factor(volume, "thicknessFactor", 0.0),
            false => 0.0,
        };
        let [red, green, blue] = shine;
        let distance = volume.get("attenuationDistance").and_then(Value::as_f64);
        let mut finish = Self {
            features,
            values: Extras {
                coat: [
                    strength,
                    factor(coat, "clearcoatRoughnessFactor", 0.0).min(1.0),
                ],
                sheen: [
                    red,
                    green,
                    blue,
                    factor(sheen, "sheenRoughnessFactor", 0.0).min(1.0),
                ],
                glass: [passes, thickness],
                specular: [tint[0], tint[1], tint[2], highlight],
            },
            coat_maps: [
                texture(coat, "clearcoatTexture", features.coat, data),
                texture(coat, "clearcoatRoughnessTexture", features.coat, data),
            ],
            sheen_maps: [
                texture(sheen, "sheenColorTexture", shines, Reading::Color),
                texture(sheen, "sheenRoughnessTexture", shines, data),
            ],
            glass_maps: [
                texture(glass, "transmissionTexture", features.glass, data),
                texture(volume, "thicknessTexture", thickness > 0.0, data),
            ],
            specular_maps,
            ior,
            absorption: Absorption {
                color: color(volume, "attenuationColor", 1.0).map(|v| v.clamp(0.0, 1.0)),
                distance: distance.filter(|distance| *distance > 0.0),
            },
        };
        finish.features.specular = finish.has_specular();
        finish
    }

    fn has_specular(&self) -> bool {
        self.values.specular != [1.0; 4]
            || self.specular_maps.iter().any(Option::is_some)
            || (self.ior != IOR && !self.features.glass)
    }

    /// Forgets the textures that have no picture.
    pub fn keep(&mut self, has_picture: impl Fn(&Map) -> bool) {
        let lists = [
            &mut self.coat_maps,
            &mut self.sheen_maps,
            &mut self.glass_maps,
            &mut self.specular_maps,
        ];
        for map in lists.into_iter().flatten() {
            *map = map.filter(&has_picture);
        }
        self.features.specular = self.has_specular();
    }

    pub fn maps(&self) -> impl Iterator<Item = &Map> {
        let lists = [
            &self.coat_maps,
            &self.sheen_maps,
            &self.glass_maps,
            &self.specular_maps,
        ];
        lists.into_iter().flatten().flatten()
    }

    /// The values where `fetch` reads the textures; the thickness is in units
    /// of the mesh.
    pub fn look(&self, fetch: impl Fn(&Map) -> [f32; 4]) -> Extras {
        let mut extras = self.values;
        let times = |value: &mut f32, map: &Option<Map>, channel: usize| {
            if let Some(map) = map {
                *value *= fetch(map)[channel];
            }
        };
        times(&mut extras.coat[0], &self.coat_maps[0], 0);
        times(&mut extras.coat[1], &self.coat_maps[1], 1);
        times(&mut extras.sheen[3], &self.sheen_maps[1], 3);
        times(&mut extras.glass[0], &self.glass_maps[0], 0);
        times(&mut extras.glass[1], &self.glass_maps[1], 1);
        times(&mut extras.specular[3], &self.specular_maps[0], 3);
        let colors = [
            (&mut extras.sheen, &self.sheen_maps[0]),
            (&mut extras.specular, &self.specular_maps[1]),
        ];
        for (color, map) in colors {
            if let Some(map) = map {
                let own = fetch(map);
                for channel in 0..3 {
                    color[channel] *= own[channel];
                }
            }
        }
        extras
    }

    /// In units of the mesh.
    pub fn thickness(&self) -> f32 {
        self.values.glass[1]
    }

    fn tint(&self) -> f32 {
        Vec3::from_slice(&self.values.specular[..3]).max_element()
    }
}

/// Surfaces that share a material of the result.
#[derive(Debug, Clone)]
pub(super) struct Kind {
    pub features: Features,
    pub double_sided: bool,
    pub ior: f64,
    pub absorption: Absorption,
    /// The largest thickness, in units of the mesh.
    pub thickest: f32,
    /// The strongest colour of highlights, at least 1.
    pub tint: f32,
}

/// A material of the original as the kinds need it.
pub(super) struct Member<'a> {
    pub finish: &'a Finish,
    pub double_sided: bool,
    /// What it covers.
    pub area: f64,
}

/// Sorts materials into kinds; returns the kind of each.
pub(super) fn sort(members: &[Member], notes: &mut Vec<String>) -> (Vec<Kind>, Vec<usize>) {
    struct Group {
        features: Features,
        members: Vec<usize>,
        area: f64,
    }
    let mut groups: Vec<Group> = Vec::new();
    for (index, member) in members.iter().enumerate() {
        let features = member.finish.features;
        match groups.iter_mut().find(|group| group.features == features) {
            Some(group) => {
                group.members.push(index);
                group.area += member.area;
            }
            None => groups.push(Group {
                features,
                members: vec![index],
                area: member.area,
            }),
        }
    }
    let count = groups.len();
    while groups.len() > MOST {
        // There are three classes, so some can always be joined.
        let near = |index: usize| {
            let own = groups[index].features;
            let others = groups
                .iter()
                .enumerate()
                .filter(|(other, group)| *other != index && group.features.class() == own.class());
            others.min_by_key(|(_, group)| group.features.distance(own))
        };
        let pairs = (0..groups.len()).filter_map(|index| Some((index, near(index)?.0)));
        let least = pairs.min_by(|a, b| groups[a.0].area.total_cmp(&groups[b.0].area));
        let Some((from, to)) = least else { break };
        let gone = std::mem::take(&mut groups[from].members);
        let (features, area) = (groups[from].features, groups[from].area);
        let group = &mut groups[to];
        group.features = group.features.with(features);
        group.members.extend(gone);
        group.area += area;
        groups.remove(from);
    }
    if groups.len() < count {
        notes.push(format!(
            "the original has {count} kinds of surfaces; similar ones were joined, so that the \
             result has no more than {MOST} materials"
        ));
    }

    let mut of_member = vec![0; members.len()];
    let mut kinds = Vec::with_capacity(groups.len());
    let mut differs = false;
    for (kind, group) in groups.iter().enumerate() {
        for member in &group.members {
            of_member[*member] = kind;
        }
        let largest = |fits: &dyn Fn(&Member) -> bool| {
            let list = group.members.iter().map(|index| &members[*index]);
            list.filter(|member| fits(member))
                .max_by(|a, b| a.area.total_cmp(&b.area))
        };
        let ior = largest(&|_| true).map_or(IOR, |member| member.finish.ior);
        let deep = |member: &Member| member.finish.thickness() > 0.0;
        let nothing = Absorption {
            color: [1.0; 3],
            distance: None,
        };
        let absorption = largest(&deep).map_or(nothing, |member| member.finish.absorption);
        let list = || group.members.iter().map(|index| &members[*index]);
        differs |= list().any(|member| {
            member.finish.ior != ior || (deep(member) && member.finish.absorption != absorption)
        });
        kinds.push(Kind {
            features: group.features,
            double_sided: list().any(|member| member.double_sided),
            ior,
            absorption,
            thickest: list().fold(0.0, |most, member| most.max(member.finish.thickness())),
            tint: list().fold(1.0, |most, member| most.max(member.finish.tint())),
        });
    }
    if differs {
        notes.push(
            "materials that became one have different indices of refraction or absorb light \
             differently; the values of the one that covers most were taken"
                .into(),
        );
    }
    (kinds, of_member)
}
