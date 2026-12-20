use super::{
    AlphaMode, AssemblyNode, Bounds, CompiledScene, Geometry, Instance, SceneStatistics,
    SourceVertexAttributes, Timings, UpAxis, Vertex, bounding_sphere, cad_source_material,
    normalization_transform, scene_fit_radius,
};
use crate::import_control::ImportControl;
use anyhow::{Context, Result, bail, ensure};
use glam::{Mat3, Mat4, Vec3, Vec4};
use quick_xml::{
    NsReader,
    events::{BytesStart, Event},
    name::{QName, ResolveResult},
};
use std::{
    collections::{HashMap, hash_map::Entry},
    fs::File,
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    path::Path,
    rc::Rc,
    str::FromStr,
    time::Instant,
};
use zip::ZipArchive;

const CORE: &[u8] = b"http://schemas.microsoft.com/3dmanufacturing/core/2015/02";
const MATERIAL: &[u8] = b"http://schemas.microsoft.com/3dmanufacturing/material/2015/02";
const PRODUCTION: &[u8] = b"http://schemas.microsoft.com/3dmanufacturing/production/2015/06";
const TRIANGLE_SETS: &[u8] = b"http://schemas.microsoft.com/3dmanufacturing/trianglesets/2021/07";
const RELATIONSHIPS: &[u8] = b"http://schemas.openxmlformats.org/package/2006/relationships";
const START_PART: &str = "http://schemas.microsoft.com/3dmanufacturing/2013/01/3dmodel";
const MAX_XML_BYTES: u64 = 512 * 1024 * 1024;
const MAX_GEOMETRY_BYTES: usize = 384 * 1024 * 1024;
const MAX_NODES: usize = 100_000;
const MAX_DEPTH: usize = 128;
const CREASE_COSINE: f32 = 0.866_025_4;

type Colour = [u8; 4];
type XmlPart<'a> = NsReader<BufReader<std::io::Take<zip::read::ZipFile<'a, File>>>>;

#[derive(Default)]
struct Part {
    objects: HashMap<u32, Object>,
    colours: HashMap<u32, Vec<Colour>>,
    build: Vec<Occurrence>,
    unit: f64,
    materials_required: bool,
}

struct Object {
    name: String,
    modifier: bool,
    property_group: Option<u32>,
    property: Option<u32>,
    body: Body,
}

enum Body {
    Empty,
    Mesh(Mesh),
    Components(Vec<Occurrence>),
}

#[derive(Default)]
struct Mesh {
    points: Vec<[f32; 3]>,
    triangles: Vec<Triangle>,
}

struct Triangle {
    indices: [u32; 3],
    group: Option<u32>,
    colours: [Option<u32>; 3],
}

struct Occurrence {
    id: u32,
    part: Option<String>,
    transform: Mat4,
}

struct Package<'a> {
    archive: ZipArchive<File>,
    entries: HashMap<String, usize>,
    xml_remaining: u64,
    control: &'a ImportControl,
}

impl Package<'_> {
    fn xml(
        &mut self,
        path: &str,
        mut visit: impl FnMut(&XmlPart<'_>, Event<'_>) -> Result<()>,
    ) -> Result<()> {
        let index = *self
            .entries
            .get(path)
            .with_context(|| format!("Missing 3MF part '{path}'"))?;
        let entry = self.archive.by_index(index)?;
        let size = entry.size();
        ensure!(
            size <= self.xml_remaining,
            "3MF package exceeds the expanded XML size limit"
        );
        let mut reader = NsReader::from_reader(BufReader::new(entry.take(size + 1)));
        reader.config_mut().trim_text(true);
        let mut buffer = Vec::new();
        let mut depth = 0;
        let mut events = 0;
        loop {
            if events % 4096 == 0 {
                self.control.check()?;
            }
            events += 1;
            let event = reader.read_event_into(&mut buffer)?;
            match &event {
                Event::Start(_) => {
                    depth += 1;
                    ensure!(depth <= MAX_DEPTH, "3MF XML is nested too deeply");
                }
                Event::End(_) => {
                    ensure!(depth > 0, "Invalid 3MF XML nesting");
                    depth -= 1;
                }
                Event::DocType(_) => bail!("A 3MF model must not contain a document type"),
                Event::Eof => break,
                _ => {}
            }
            visit(&reader, event)?;
            buffer.clear();
        }
        ensure!(depth == 0, "Incomplete 3MF XML");
        ensure!(
            reader.into_inner().into_inner().limit() == 1,
            "Invalid size for 3MF part '{path}'"
        );
        self.xml_remaining -= size;
        Ok(())
    }

    fn root(&mut self) -> Result<String> {
        let mut root = None;
        self.xml("_rels/.rels", |reader, event| {
            let (Event::Empty(element) | Event::Start(element)) = event else {
                return Ok(());
            };
            let (ns, name) = reader.resolver().resolve_element(element.name());
            if namespace(&ns, RELATIONSHIPS)
                && name.as_ref() == b"Relationship"
                && attribute(&element, b"Type")?.as_deref() == Some(START_PART)
            {
                ensure!(root.is_none(), "Multiple 3MF StartPart relationships");
                ensure!(
                    attribute(&element, b"TargetMode")?
                        .as_deref()
                        .is_none_or(|mode| mode == "Internal"),
                    "A 3MF StartPart must be inside the archive"
                );
                root = Some(part_path(
                    &attribute(&element, b"Target")?.context("Missing 3MF StartPart target")?,
                )?);
            }
            Ok(())
        })?;
        root.context("Missing 3MF StartPart relationship")
    }

    fn model(&mut self, path: &str) -> Result<Part> {
        let mut parser = ModelParser::default();
        self.xml(path, |reader, event| {
            match event {
                Event::Start(element) => parser.element(reader, &element, false)?,
                Event::Empty(element) => parser.element(reader, &element, true)?,
                Event::End(_) => {
                    parser.stack.pop();
                }
                _ => {}
            }
            Ok(())
        })
        .with_context(|| format!("Invalid 3MF model part '{path}'"))?;
        ensure!(
            parser.part.unit > 0.0 && parser.resources && parser.build,
            "3MF model requires resources and a build"
        );
        Ok(parser.part)
    }
}

fn namespace(result: &ResolveResult<'_>, uri: &[u8]) -> bool {
    matches!(result, ResolveResult::Bound(ns) if ns.as_ref() == uri)
}

fn part_path(path: &str) -> Result<String> {
    // OPC paths are internal URIs. Canonicalize both references and ZIP names
    // so encoded spaces and ASCII case variations identify the same part.
    let bytes = path.trim_start_matches('/').as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        index += 1;
        if byte == b'%' {
            let end = index + 2;
            let hex = bytes.get(index..end).context("Invalid 3MF part escape")?;
            let byte = u8::from_str_radix(std::str::from_utf8(hex)?, 16)?;
            ensure!(
                !matches!(byte, b'/' | b'\\'),
                "Invalid escaped 3MF path separator"
            );
            decoded.push(byte);
            index = end;
        } else {
            decoded.push(byte);
        }
    }
    let path = String::from_utf8(decoded)?;
    ensure!(
        !path.contains(['\\', ':', '?', '#', '\0'])
            && path
                .split('/')
                .all(|segment| !matches!(segment, "" | "." | "..")),
        "Invalid 3MF part path"
    );
    Ok(path.to_ascii_lowercase())
}

fn attribute<'a>(
    element: &'a BytesStart<'_>,
    name: &[u8],
) -> Result<Option<std::borrow::Cow<'a, str>>> {
    element
        .try_get_attribute(name)?
        .map(|attribute| attribute.unescape_value().map_err(Into::into))
        .transpose()
}

fn number<T: FromStr>(value: &[u8]) -> Result<T> {
    std::str::from_utf8(value)?
        .parse()
        .ok()
        .context("Invalid 3MF number")
}

fn integer(element: &BytesStart<'_>, name: &[u8]) -> Result<Option<u32>> {
    element
        .try_get_attribute(name)?
        .map(|attribute| number(&attribute.value))
        .transpose()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tag {
    Model,
    Resources,
    Build,
    Object,
    Mesh,
    Vertices,
    Triangles,
    Components,
    Palette,
    Other,
}

#[derive(Default)]
struct ModelParser {
    part: Part,
    stack: Vec<Tag>,
    object: u32,
    palette: u32,
    resources: bool,
    build: bool,
}

impl ModelParser {
    fn element<R: BufRead>(
        &mut self,
        reader: &NsReader<R>,
        element: &BytesStart<'_>,
        empty: bool,
    ) -> Result<()> {
        use Tag::*;
        let (ns, name) = reader.resolver().resolve_element(element.name());
        let parent = self.stack.last().copied();
        let mut tag = Other;
        if namespace(&ns, CORE) {
            tag = match (parent, name.as_ref()) {
                (None, b"model") => {
                    ensure!(self.part.unit == 0.0, "Multiple 3MF model roots");
                    self.part.unit = match attribute(element, b"unit")?
                        .as_deref()
                        .unwrap_or("millimeter")
                    {
                        "micron" => 1e-6,
                        "millimeter" => 1e-3,
                        "centimeter" => 1e-2,
                        "inch" => 0.0254,
                        "foot" => 0.3048,
                        "meter" => 1.0,
                        unit => bail!("Unknown 3MF unit '{unit}'"),
                    };
                    if let Some(required) = attribute(element, b"requiredextensions")? {
                        for prefix in required.split_whitespace() {
                            let name = format!("{prefix}:model");
                            let (ns, _) = reader.resolver().resolve_element(QName(name.as_bytes()));
                            let ResolveResult::Bound(ns) = ns else {
                                bail!("Undeclared required 3MF extension '{prefix}'");
                            };
                            match ns.as_ref() {
                                MATERIAL => self.part.materials_required = true,
                                CORE | PRODUCTION | TRIANGLE_SETS => {}
                                uri => bail!(
                                    "Unsupported required 3MF extension '{}'",
                                    String::from_utf8_lossy(uri)
                                ),
                            }
                        }
                    }
                    Model
                }
                (Some(Model), b"resources") => {
                    ensure!(!self.resources, "Duplicate 3MF resources");
                    self.resources = true;
                    Resources
                }
                (Some(Model), b"build") => {
                    ensure!(!self.build, "Duplicate 3MF build");
                    self.build = true;
                    Build
                }
                (Some(Build), b"item") => {
                    self.part.build.push(occurrence(reader, element)?);
                    Other
                }
                (Some(Resources), b"object") => {
                    self.object = integer(element, b"id")?.context("Missing 3MF object id")?;
                    let name = attribute(element, b"name")?
                        .filter(|name| !name.trim().is_empty())
                        .or(attribute(element, b"partnumber")?)
                        .map_or_else(|| "Object".into(), |name| name.into_owned());
                    let entry = self.part.objects.entry(self.object);
                    let Entry::Vacant(entry) = entry else {
                        bail!("Duplicate 3MF object id")
                    };
                    entry.insert(super::three_mf::Object {
                        name,
                        modifier: attribute(element, b"type")?.as_deref() == Some("other"),
                        property_group: integer(element, b"pid")?,
                        property: integer(element, b"pindex")?,
                        body: Body::Empty,
                    });
                    Object
                }
                (Some(Object), b"mesh") => {
                    self.set_body(Body::Mesh(super::three_mf::Mesh::default()))?;
                    Mesh
                }
                (Some(Object), b"components") => {
                    self.set_body(Body::Components(Vec::new()))?;
                    Components
                }
                (Some(Mesh), b"vertices") => Vertices,
                (Some(Mesh), b"triangles") => Triangles,
                (Some(Vertices), b"vertex") => {
                    let mut point = [None; 3];
                    for attribute in element.attributes() {
                        let attribute = attribute?;
                        let axis = match attribute.key.as_ref() {
                            b"x" => 0,
                            b"y" => 1,
                            b"z" => 2,
                            _ => continue,
                        };
                        point[axis] = Some(number(&attribute.value)?);
                    }
                    let [Some(x), Some(y), Some(z)] = point else {
                        bail!("Incomplete 3MF vertex")
                    };
                    let point = Vec3::new(x, y, z);
                    ensure!(point.is_finite(), "Nonfinite 3MF vertex");
                    self.mesh().points.push(point.to_array());
                    Other
                }
                (Some(Triangles), b"triangle") => {
                    self.mesh().triangles.push(parse_triangle(element)?);
                    Other
                }
                (Some(Components), b"component") => {
                    let Body::Components(parts) =
                        &mut self.part.objects.get_mut(&self.object).unwrap().body
                    else {
                        unreachable!()
                    };
                    parts.push(occurrence(reader, element)?);
                    Other
                }
                (Some(Resources), b"basematerials") => self.palette(element)?,
                (Some(Palette), b"base") => {
                    self.add_colour(element, b"displaycolor", false)?;
                    Other
                }
                _ => Other,
            };
        } else if namespace(&ns, MATERIAL) {
            tag = match (parent, name.as_ref()) {
                (Some(Resources), b"colorgroup") => self.palette(element)?,
                (Some(Palette), b"color") => {
                    self.add_colour(element, b"color", true)?;
                    Other
                }
                _ => Other,
            };
        }
        if !empty {
            self.stack.push(tag);
        }
        Ok(())
    }

    fn set_body(&mut self, body: Body) -> Result<()> {
        let slot = &mut self.part.objects.get_mut(&self.object).unwrap().body;
        ensure!(
            matches!(slot, Body::Empty),
            "3MF object has multiple geometry definitions"
        );
        *slot = body;
        Ok(())
    }

    fn mesh(&mut self) -> &mut Mesh {
        let Body::Mesh(mesh) = &mut self.part.objects.get_mut(&self.object).unwrap().body else {
            unreachable!()
        };
        mesh
    }

    fn palette(&mut self, element: &BytesStart<'_>) -> Result<Tag> {
        self.palette = integer(element, b"id")?.context("Missing 3MF material group id")?;
        let Entry::Vacant(entry) = self.part.colours.entry(self.palette) else {
            bail!("Duplicate 3MF material group id")
        };
        entry.insert(Vec::new());
        Ok(Tag::Palette)
    }

    fn add_colour(&mut self, element: &BytesStart<'_>, name: &[u8], opaque: bool) -> Result<()> {
        let value = attribute(element, name)?.context("Missing 3MF colour")?;
        let hex = value.strip_prefix('#').context("Invalid 3MF colour")?;
        let channels = u32::from_str_radix(hex, 16)?;
        let mut rgba = match hex.len() {
            6 => ((channels << 8) | 255).to_be_bytes(),
            8 => channels.to_be_bytes(),
            _ => bail!("Invalid 3MF colour"),
        };
        if opaque {
            rgba[3] = 255;
        }
        self.part.colours.get_mut(&self.palette).unwrap().push(rgba);
        Ok(())
    }
}

fn occurrence<R: BufRead>(reader: &NsReader<R>, element: &BytesStart<'_>) -> Result<Occurrence> {
    let id = integer(element, b"objectid")?.context("Missing 3MF object reference")?;
    let mut part = None;
    for attribute in element.attributes() {
        let attribute = attribute?;
        let (ns, name) = reader.resolver().resolve_attribute(attribute.key);
        if name.as_ref() == b"path" && namespace(&ns, PRODUCTION) {
            part = Some(part_path(&attribute.unescape_value()?)?);
        }
    }
    let transform = if let Some(value) = attribute(element, b"transform")? {
        let mut numbers = value.split_ascii_whitespace();
        let mut values = [0.0; 12];
        for value in &mut values {
            *value = numbers
                .next()
                .context("Incomplete 3MF transform")?
                .parse::<f32>()?;
        }
        ensure!(
            numbers.next().is_none(),
            "3MF transform must have 12 entries"
        );
        // The serialized rows use row vectors. Read them as columns for glam.
        Mat4::from_cols(
            Vec4::new(values[0], values[1], values[2], 0.0),
            Vec4::new(values[3], values[4], values[5], 0.0),
            Vec4::new(values[6], values[7], values[8], 0.0),
            Vec4::new(values[9], values[10], values[11], 1.0),
        )
    } else {
        Mat4::IDENTITY
    };
    ensure!(transform.is_finite(), "Nonfinite 3MF transform");
    Ok(Occurrence {
        id,
        part,
        transform,
    })
}

fn parse_triangle(element: &BytesStart<'_>) -> Result<Triangle> {
    let mut indices = [None; 3];
    let mut colours = [None; 3];
    let mut group = None;
    for attribute in element.attributes() {
        let attribute = attribute?;
        let slot = match attribute.key.as_ref() {
            b"v1" => &mut indices[0],
            b"v2" => &mut indices[1],
            b"v3" => &mut indices[2],
            b"pid" => &mut group,
            b"p1" => &mut colours[0],
            b"p2" => &mut colours[1],
            b"p3" => &mut colours[2],
            _ => continue,
        };
        *slot = Some(number(&attribute.value)?);
    }
    let [Some(a), Some(b), Some(c)] = indices else {
        bail!("Incomplete 3MF triangle")
    };
    Ok(Triangle {
        indices: [a, b, c],
        group,
        colours,
    })
}

struct Compiler<'a> {
    package: Package<'a>,
    parts: HashMap<String, Rc<Part>>,
    geometry_ids: HashMap<(String, u32, bool), (usize, usize)>,
    geometries: Vec<Geometry>,
    instances: Vec<Instance>,
    assembly: Vec<AssemblyNode>,
    ancestry: Vec<(String, u32)>,
    bounds: Bounds,
    remaining: usize,
    source_colours: bool,
    default_colour: [f32; 4],
}

impl Compiler<'_> {
    fn part(&mut self, path: &str) -> Result<Rc<Part>> {
        Ok(match self.parts.entry(path.to_owned()) {
            Entry::Occupied(entry) => Rc::clone(entry.get()),
            Entry::Vacant(entry) => Rc::clone(entry.insert(Rc::new(self.package.model(path)?))),
        })
    }

    fn visit(
        &mut self,
        path: &str,
        part: &Part,
        reference: &Occurrence,
        world: Mat4,
        parent: Option<usize>,
    ) -> Result<()> {
        self.package.control.check()?;
        ensure!(
            self.ancestry.len() < MAX_DEPTH && self.assembly.len() < MAX_NODES,
            "3MF assembly exceeds the nesting or instance limit"
        );
        let external;
        let (path, target) = if let Some(target) = &reference.part {
            external = self.part(target)?;
            (target.as_str(), external.as_ref())
        } else {
            (path, part)
        };
        let key = (path.to_owned(), reference.id);
        ensure!(
            !self.ancestry.contains(&key),
            "Cyclic 3MF component reference"
        );
        let object = target
            .objects
            .get(&reference.id)
            .with_context(|| format!("Missing 3MF object {} in '{path}'", reference.id))?;
        if object.modifier {
            return Ok(());
        }
        let transform = world
            * reference.transform
            * Mat4::from_scale(Vec3::splat((target.unit / part.unit) as f32));
        let linear = Mat3::from_mat4(transform);
        let determinant = linear.determinant();
        ensure!(
            transform.is_finite() && determinant.is_finite(),
            "Invalid 3MF instance transform"
        );
        let normal_transform = if determinant == 0.0 {
            // Cofactors transform oriented triangle areas even when the
            // placement flattens the mesh and has no inverse.
            let Mat3 {
                x_axis,
                y_axis,
                z_axis,
            } = linear;
            Mat3::from_cols(
                y_axis.cross(z_axis),
                z_axis.cross(x_axis),
                x_axis.cross(y_axis),
            )
        } else {
            linear.inverse().transpose()
        };
        if normal_transform == Mat3::ZERO {
            // A line or point placement leaves no drawable triangles.
            return Ok(());
        }
        ensure!(
            normal_transform.is_finite(),
            "Invalid 3MF instance normal transform"
        );
        let node = self.assembly.len();
        self.assembly.push(AssemblyNode {
            name: object.name.clone(),
            parent,
            instance: None,
        });
        match &object.body {
            Body::Components(components) => {
                self.ancestry.push(key);
                for component in components {
                    self.visit(path, target, component, transform, Some(node))?;
                }
                self.ancestry.pop();
            }
            Body::Mesh(mesh) if !mesh.triangles.is_empty() => {
                let mirrored = determinant < 0.0;
                let (geometry, material) =
                    match self
                        .geometry_ids
                        .entry((path.to_owned(), reference.id, mirrored))
                    {
                        Entry::Occupied(entry) => *entry.get(),
                        Entry::Vacant(entry) => {
                            let (geometry, translucent) = geometry(
                                mesh,
                                object,
                                target,
                                mirrored,
                                self.source_colours,
                                self.default_colour,
                                &mut self.remaining,
                                self.package.control,
                            )?;
                            let index = self.geometries.len();
                            self.geometries.push(geometry);
                            *entry.insert((index, usize::from(translucent)))
                        }
                    };
                self.bounds
                    .include_transformed(&self.geometries[geometry].bounds, transform);
                self.assembly[node].instance = Some(self.instances.len());
                self.instances.push(Instance {
                    geometry,
                    material,
                    transform,
                    normal_transform,
                    node_name: Some(object.name.clone()),
                });
            }
            Body::Mesh(_) => {}
            Body::Empty => bail!(
                "3MF object '{}' has no supported mesh or components",
                object.name
            ),
        }
        Ok(())
    }
}

fn corner_colours(
    triangle: &Triangle,
    object: &Object,
    part: &Part,
) -> Result<[Option<Colour>; 3]> {
    let Some(group) = triangle.group.or(object.property_group) else {
        return Ok([None; 3]);
    };
    let Some(palette) = part.colours.get(&group) else {
        ensure!(
            !part.materials_required,
            "Unsupported property group {group} in required 3MF materials"
        );
        return Ok([None; 3]);
    };
    let first = triangle.colours[0].or(object.property);
    let mut result = [None; 3];
    for (i, colour) in result.iter_mut().enumerate() {
        if let Some(index) = triangle.colours[i].or(first) {
            *colour = Some(
                *palette
                    .get(index as usize)
                    .context("3MF colour index out of bounds")?,
            );
        }
    }
    Ok(result)
}

#[derive(Default, Clone, Copy)]
struct PointNormal {
    first: Vec3,
    sum: Vec3,
    sharp: bool,
}

fn face_normal(mesh: &Mesh, triangle: &Triangle) -> Result<Vec3> {
    let [a, b, c] = triangle
        .indices
        .map(|index| mesh.points.get(index as usize).copied());
    let (Some(a), Some(b), Some(c)) = (a, b, c) else {
        bail!("3MF triangle vertex index out of bounds")
    };
    let a = Vec3::from_array(a);
    Ok((Vec3::from_array(b) - a).cross(Vec3::from_array(c) - a))
}

fn linear_colour(c: Colour) -> [f32; 4] {
    let [r, g, b, a] = c.map(|c| f32::from(c) / 255.0);
    let convert = |c: f32| {
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    [convert(r), convert(g), convert(b), a]
}

fn budget(remaining: &mut usize, bytes: usize) -> Result<()> {
    *remaining = remaining
        .checked_sub(bytes)
        .context("3MF geometry exceeds the preview memory limit")?;
    Ok(())
}

fn geometry(
    mesh: &Mesh,
    object: &Object,
    part: &Part,
    mirrored: bool,
    source_colours: bool,
    default_colour: [f32; 4],
    remaining: &mut usize,
    control: &ImportControl,
) -> Result<(Geometry, bool)> {
    budget(
        remaining,
        mesh.triangles.len().saturating_mul(3 * size_of::<u32>()),
    )?;
    let mut point_normals = vec![PointNormal::default(); mesh.points.len()];
    for (i, triangle) in mesh.triangles.iter().enumerate() {
        if i % 4096 == 0 {
            control.check()?;
        }
        let face = face_normal(mesh, triangle)?;
        if let Some(normal) = face.try_normalize() {
            for index in triangle.indices {
                let point = &mut point_normals[index as usize];
                if point.first == Vec3::ZERO {
                    point.first = normal;
                } else if point.first.dot(normal) < CREASE_COSINE {
                    point.sharp = true;
                }
                point.sum += face;
            }
        }
    }

    let mut vertices = Vec::new();
    let mut indices = Vec::with_capacity(mesh.triangles.len() * 3);
    let mut source_attributes = source_colours.then(Vec::new);
    let mut translucent = false;
    let mut shared = vec![None; mesh.points.len()];
    let mut variants = HashMap::new();
    let vertex_bytes = size_of::<Vertex>()
        + if source_colours {
            size_of::<SourceVertexAttributes>()
        } else {
            0
        };
    for (i, triangle) in mesh.triangles.iter().enumerate() {
        if i % 4096 == 0 {
            control.check()?;
        }
        let Some(face) = face_normal(mesh, triangle)?.try_normalize() else {
            continue;
        };
        let colours = if source_colours || part.materials_required {
            corner_colours(triangle, object, part)?
        } else {
            [None; 3]
        };
        let order = if mirrored { [0, 2, 1] } else { [0, 1, 2] };
        for corner in order {
            let index = triangle.indices[corner] as usize;
            let point = point_normals[index];
            let normal = if point.sharp {
                face
            } else {
                point.sum.try_normalize().unwrap_or(face)
            }
            .to_array();
            let colour = if source_colours {
                colours[corner]
            } else {
                None
            };
            let append = |vertices: &mut Vec<Vertex>,
                          source_attributes: &mut Option<Vec<SourceVertexAttributes>>,
                          translucent: &mut bool,
                          remaining: &mut usize|
             -> Result<u32> {
                budget(remaining, vertex_bytes)?;
                let output = u32::try_from(vertices.len())?;
                vertices.push(Vertex {
                    position: mesh.points[index],
                    normal,
                });
                if let Some(attributes) = source_attributes {
                    let color = colour.map_or(default_colour, linear_colour);
                    *translucent |= colour.is_some_and(|rgba| rgba[3] < 255);
                    attributes.push(SourceVertexAttributes {
                        tex_coord_0: [0.0; 2],
                        tex_coord_1: [0.0; 2],
                        color,
                    });
                }
                Ok(output)
            };
            let output = if !point.sharp
                && let Some((existing, vertex)) = shared[index]
                && existing == colour
            {
                vertex
            } else if !point.sharp && shared[index].is_none() {
                let vertex = append(
                    &mut vertices,
                    &mut source_attributes,
                    &mut translucent,
                    remaining,
                )?;
                shared[index] = Some((colour, vertex));
                vertex
            } else {
                match variants.entry((index, normal.map(f32::to_bits), colour)) {
                    Entry::Occupied(entry) => *entry.get(),
                    Entry::Vacant(entry) => *entry.insert(append(
                        &mut vertices,
                        &mut source_attributes,
                        &mut translucent,
                        remaining,
                    )?),
                }
            };
            indices.push(output);
        }
    }
    ensure!(
        !vertices.is_empty(),
        "3MF mesh contains no nondegenerate triangles"
    );
    let bounds = Bounds::from_position_iter(vertices.iter().map(|vertex| vertex.position));
    let (bounding_center, bounding_radius) = bounding_sphere(&vertices, &bounds);
    Ok((
        Geometry {
            step_face_ids: Vec::new(),
            vertices,
            source_attributes,
            indices,
            bounds,
            bounding_center,
            bounding_radius,
        },
        translucent,
    ))
}

pub(super) fn compile(
    path: &Path,
    source_colours: bool,
    default_colour: [f32; 4],
    timings: &mut Timings,
    control: &ImportControl,
) -> Result<(CompiledScene, f64)> {
    let started = Instant::now();
    let mut file = File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut chunk = vec![0; 256 * 1024];
    loop {
        control.check()?;
        let len = file.read(&mut chunk)?;
        if len == 0 {
            break;
        }
        hasher.update(&chunk[..len]);
    }
    let source_hash = hasher.finalize().to_hex().to_string();
    file.seek(SeekFrom::Start(0))?;
    let archive = ZipArchive::new(file).context("Invalid 3MF ZIP package")?;
    let mut entries = HashMap::new();
    for i in 0..archive.len() {
        if i % 4096 == 0 {
            control.check()?;
        }
        let name = archive
            .name_for_index(i)
            .context("Invalid 3MF ZIP entry")??;
        if name.ends_with('/') {
            continue;
        }
        let path = part_path(&name)?;
        ensure!(entries.insert(path, i).is_none(), "Duplicate 3MF ZIP part");
    }
    let mut compiler = Compiler {
        package: Package {
            archive,
            entries,
            xml_remaining: MAX_XML_BYTES,
            control,
        },
        parts: HashMap::new(),
        geometry_ids: HashMap::new(),
        geometries: Vec::new(),
        instances: Vec::new(),
        assembly: Vec::new(),
        ancestry: Vec::new(),
        bounds: Bounds::empty(),
        remaining: MAX_GEOMETRY_BYTES,
        source_colours,
        default_colour,
    };
    let root = compiler.package.root()?;
    let part = compiler.part(&root)?;
    let normalization = normalization_transform(UpAxis::Z);
    for item in &part.build {
        compiler.visit(&root, &part, item, normalization, None)?;
    }
    let Compiler {
        geometries,
        instances,
        assembly,
        bounds,
        ..
    } = compiler;
    ensure!(
        !instances.is_empty() && !bounds.is_empty(),
        "3MF build contains no displayable mesh"
    );
    let fit_radius = scene_fit_radius(&geometries, &instances, &bounds);
    let mut materials = vec![cad_source_material()];
    if instances.iter().any(|instance| instance.material != 0) {
        materials.push(super::SourceMaterial {
            alpha_mode: AlphaMode::Blend,
            ..cad_source_material()
        });
    }
    let statistics = SceneStatistics {
        nodes: assembly.len() as u64,
        mesh_primitives: instances.len() as u64,
        unique_geometries: geometries.len() as u64,
        instances: instances.len() as u64,
        vertices: geometries
            .iter()
            .map(|geometry| geometry.vertices.len() as u64)
            .sum(),
        triangles: geometries
            .iter()
            .map(|geometry| geometry.indices.len() as u64 / 3)
            .sum(),
        duplicate_geometries_removed: 0,
        materials: materials.len() as u64,
        textures: 0,
        bounds,
    };
    timings.record("3mf_import", started.elapsed());
    Ok((
        CompiledScene {
            source_hash,
            geometries,
            instances,
            assembly,
            materials,
            textures: Vec::new(),
            bounds,
            fit_radius,
            statistics,
        },
        part.unit,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::MaterialMode, scene::compile_scene_for_render_with_units};
    use std::io::Write;
    use zip::{ZipWriter, write::SimpleFileOptions};

    fn package(parts: &[(&str, &str)]) -> (tempfile::TempDir, std::path::PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("assembly.3MF");
        let mut archive = ZipWriter::new(File::create(&path).unwrap());
        let options =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        archive.start_file("_rels/.rels", options).unwrap();
        archive.write_all(br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="model" Type="http://schemas.microsoft.com/3dmanufacturing/2013/01/3dmodel" Target="/3D/main.model" /></Relationships>"#).unwrap();
        for &(name, xml) in parts {
            archive.start_file(name, options).unwrap();
            archive.write_all(xml.as_bytes()).unwrap();
        }
        archive.finish().unwrap();
        (directory, path)
    }

    #[test]
    fn production_instances_keep_hierarchy_units_colours_and_winding() {
        let (_directory, path) = package(&[
            (
                "3D/main.model",
                r#"
                <model xmlns="http://schemas.microsoft.com/3dmanufacturing/core/2015/02"
                    xmlns:production="http://schemas.microsoft.com/3dmanufacturing/production/2015/06"
                    requiredextensions="production">
                  <resources><object id="1" name="Bracket assembly"><components>
                    <component objectid="1" production:path="/3D/parts/bracket%20mesh.model"/>
                    <component objectid="1" production:path="/3d/parts/bracket%20mesh.model"
                      transform="1 0 0 0 1 0 0 0 1 40 0 0"/>
                    <component objectid="1" production:path="/3D/parts/bracket%20mesh.model"
                      transform="-1 0 0 0 1 0 0 0 1 0 0 0"/>
                  </components></object></resources>
                  <build><item objectid="1" transform="1 0 0 0 1 0 0 0 1 0 0 10"/></build>
                </model>"#,
            ),
            (
                "3D/parts/bracket mesh.model",
                r##"
                <model xmlns="http://schemas.microsoft.com/3dmanufacturing/core/2015/02"
                    xmlns:materials="http://schemas.microsoft.com/3dmanufacturing/material/2015/02"
                    requiredextensions="materials" unit="inch">
                  <resources>
                    <materials:colorgroup id="2"><materials:color color="#FF0000" />
                      <materials:color color="#00FF00" /><materials:color color="#0000FF" />
                    </materials:colorgroup>
                    <object id="1" name="Bracket"><mesh><vertices>
                      <vertex x="0" y="0" z="0"/><vertex x="1" y="0" z="0"/>
                      <vertex x="0" y="0" z="1"/>
                    </vertices><triangles>
                      <triangle v1="0" v2="1" v3="2" pid="2" p1="0" p2="1" p3="2"/>
                    </triangles></mesh></object>
                  </resources><build/>
                </model>"##,
            ),
        ]);
        let (scene, unit) = compile_scene_for_render_with_units(
            &path,
            UpAxis::Y,
            MaterialMode::Source,
            [1.0; 4],
            &mut Timings::default(),
            &ImportControl::default(),
        )
        .unwrap();

        assert_eq!(unit, Some(0.001));
        assert_eq!(scene.assembly.len(), 4);
        assert_eq!(scene.assembly[0].name, "Bracket assembly");
        assert!(
            scene.assembly[1..]
                .iter()
                .all(|node| node.name == "Bracket" && node.parent == Some(0))
        );
        assert_eq!(scene.instances.len(), 3);
        assert_eq!(scene.geometries.len(), 2);
        assert_eq!(scene.instances[0].geometry, scene.instances[1].geometry);
        assert!((scene.bounds.min[0] + 25.4).abs() < 0.0001);
        assert!((scene.bounds.max[0] - 65.4).abs() < 0.0001);
        assert!((scene.bounds.max[1] - 35.4).abs() < 0.0001);
        for instance in &scene.instances {
            let mesh = &scene.geometries[instance.geometry];
            let [a, b, c] = std::array::from_fn(|i| {
                instance.transform.transform_point3(Vec3::from_array(
                    mesh.vertices[mesh.indices[i] as usize].position,
                ))
            });
            let normal = Vec3::from_array(mesh.vertices[mesh.indices[0] as usize].normal);
            assert!((b - a).cross(c - a).dot(instance.normal_transform * normal) > 0.0);
        }
        let colours = scene.geometries[0].source_attributes.as_ref().unwrap();
        assert_eq!(colours[0].color, [1.0, 0.0, 0.0, 1.0]);
        assert_eq!(colours[1].color, [0.0, 1.0, 0.0, 1.0]);
        assert_eq!(colours[2].color, [0.0, 0.0, 1.0, 1.0]);
    }

    #[test]
    fn cycle_is_rejected_before_rendering() {
        let (_directory, path) = package(&[(
            "3D/main.model",
            r#"
            <model xmlns="http://schemas.microsoft.com/3dmanufacturing/core/2015/02">
              <resources><object id="1"><components><component objectid="1" />
              </components></object></resources><build><item objectid="1" /></build>
            </model>"#,
        )]);
        let result = compile(
            &path,
            false,
            [1.0; 4],
            &mut Timings::default(),
            &ImportControl::default(),
        );
        assert!(matches!(result, Err(error) if error.to_string().contains("Cyclic 3MF component")));
    }

    #[test]
    fn flattened_placements_do_not_discard_the_build() {
        let (_directory, path) = package(&[(
            "3D/main.model",
            r#"
            <model xmlns="http://schemas.microsoft.com/3dmanufacturing/core/2015/02">
              <resources><object id="1" type="surface"><mesh><vertices>
                <vertex x="0" y="0" z="0"/><vertex x="1" y="0" z="0"/>
                <vertex x="0" y="1" z="0"/>
              </vertices><triangles><triangle v1="0" v2="1" v3="2"/>
              </triangles></mesh></object></resources>
              <build>
                <item objectid="1" transform="1 0 0 0 1 0 0 0 0 0 0 0"/>
                <item objectid="1" transform="1 0 0 0 0 0 0 0 0 0 0 0"/>
                <item objectid="1" transform="1 0 0 0 1 0 0 0 1 3 0 0"/>
              </build>
            </model>"#,
        )]);
        let (scene, _) = compile(
            &path,
            false,
            [1.0; 4],
            &mut Timings::default(),
            &ImportControl::default(),
        )
        .unwrap();
        assert_eq!(scene.instances.len(), 2);
        assert_eq!(scene.geometries.len(), 1);
        assert_eq!(scene.bounds.max[0], 4.0);
        assert!(
            ((scene.instances[0].normal_transform * Vec3::Z).normalize() - Vec3::Y).length() < 1e-6
        );
    }
}
