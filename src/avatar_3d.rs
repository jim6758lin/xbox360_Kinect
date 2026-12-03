//! 路線 B：真 3D 虛擬角色渲染引擎（`wgpu` 離線渲染 ＋ `gltf` VRM / GLB 骨骼蒙皮）
//!
//! 支援：
//! 1. 內建 3D 骨架蒙皮機械人偶（無需外部檔案即可立即體驗 3D 動作追蹤）
//! 2. 載入標準 `.vrm`（VRM 0.x `VRM` / VRM 1.0 `VRMC_vrm`）與 `.glb` 人形骨骼模型
//! 3. 即時將 `AvatarPoseInput`（Kinect 或一般 Webcam AI 骨架）透過四元數最短弧（`Quat::from_rotation_arc`）
//!    重定向至 3D 骨骼，經 `wgpu` 離線渲染為 640×480 RGBA8 透明背景影格並疊加於虛擬背景之上

use crate::avatar::AvatarPoseInput;
use bytemuck::{Pod, Zeroable};
use glam::{Mat4, Quat, Vec3};
use kinect_vcam_ipc::{VCAM_HEIGHT, VCAM_WIDTH};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::HashMap;
use std::path::Path;
use wgpu::util::DeviceExt;

/// 內建 3D 虛擬角色款式
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Builtin3DModelKind {
    #[default]
    CyberGuardian,
    GundamStyle,
    Kenshiro,
    ClassicMecha,
}

impl Builtin3DModelKind {
    /// 回傳所有內建 3D 角色選項與中文標籤
    pub fn all_with_labels() -> &'static [(Builtin3DModelKind, &'static str)] {
        &[
            (Builtin3DModelKind::CyberGuardian, "✨ 高精細 3D 賽博守護者"),
            (Builtin3DModelKind::GundamStyle, "🛡️ 高精細 3D 蒼穹鋼彈機甲"),
            (Builtin3DModelKind::Kenshiro, "👊 高精細 3D 北斗神拳·拳四郎"),
            (Builtin3DModelKind::ClassicMecha, "🤖 經典 3D 方塊機甲"),
        ]
    }

    /// 取得內建 3D 角色中文名稱
    pub fn label(&self) -> &'static str {
        Self::all_with_labels()
            .iter()
            .find(|(k, _)| k == self)
            .map(|(_, l)| *l)
            .unwrap_or("✨ 高精細 3D 賽博守護者")
    }
}

/// 單一模型最大支援骨骼數量
const MAX_JOINTS: usize = 256;

/// WGSL 3D 骨骼蒙皮與半卡通三點打光著色器
const SHADER_WGSL: &str = r#"
struct CameraUniform {
    view_proj: mat4x4<f32>,
    light_dir: vec4<f32>,
    rim_color: vec4<f32>,
};

struct MaterialUniform {
    base_color: vec4<f32>,
    alpha_cutoff: f32,
    use_texture: f32,
    _pad0: f32,
    _pad1: f32,
};

@group(0) @binding(0) var<uniform> camera: CameraUniform;
@group(0) @binding(1) var<storage, read> joints: array<mat4x4<f32>>;

@group(1) @binding(0) var<uniform> material: MaterialUniform;
@group(1) @binding(1) var base_tex: texture_2d<f32>;
@group(1) @binding(2) var base_sampler: sampler;

struct VertexIn {
    @location(0) pos: vec3<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) uv: vec2<f32>,
    @location(3) color: vec4<f32>,
    @location(4) joint_ids: vec4<u32>,
    @location(5) weights: vec4<f32>,
};

struct VertexOut {
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) world_normal: vec3<f32>,
    @location(1) uv: vec2<f32>,
    @location(2) color: vec4<f32>,
    @location(3) world_pos: vec3<f32>,
};

@vertex
fn vs_main(v: VertexIn) -> VertexOut {
    var skin_mat = mat4x4<f32>(
        vec4<f32>(1.0, 0.0, 0.0, 0.0),
        vec4<f32>(0.0, 1.0, 0.0, 0.0),
        vec4<f32>(0.0, 0.0, 1.0, 0.0),
        vec4<f32>(0.0, 0.0, 0.0, 1.0),
    );
    let w_sum = v.weights.x + v.weights.y + v.weights.z + v.weights.w;
    if (w_sum > 0.0001) {
        let nw = v.weights / w_sum;
        skin_mat =
            joints[min(v.joint_ids.x, 255u)] * nw.x +
            joints[min(v.joint_ids.y, 255u)] * nw.y +
            joints[min(v.joint_ids.z, 255u)] * nw.z +
            joints[min(v.joint_ids.w, 255u)] * nw.w;
    }

    let world_p = skin_mat * vec4<f32>(v.pos, 1.0);
    let world_n = normalize((skin_mat * vec4<f32>(v.normal, 0.0)).xyz);

    var out: VertexOut;
    out.clip_pos = camera.view_proj * world_p;
    out.world_normal = world_n;
    out.uv = v.uv;
    out.color = v.color;
    out.world_pos = world_p.xyz;
    return out;
}

@fragment
fn fs_main(in: VertexOut) -> @location(0) vec4<f32> {
    var texel = vec4<f32>(1.0, 1.0, 1.0, 1.0);
    if (material.use_texture > 0.5) {
        texel = textureSample(base_tex, base_sampler, in.uv);
    }
    var albedo = texel * material.base_color * in.color;
    if (material.alpha_cutoff > 0.0 && albedo.a < material.alpha_cutoff) {
        discard;
    }

    let n = normalize(in.world_normal);
    let l = normalize(camera.light_dir.xyz);
    let ndotl = max(dot(n, l), 0.0);
    // 柔和半蘭伯特 + 階調卡通補光，使 VRM 與 3D 人偶在視訊中輪廓清晰
    let half_lambert = clamp(dot(n, l) * 0.5 + 0.5, 0.0, 1.0);
    let toon = smoothstep(0.35, 0.68, half_lambert);
    let key = mix(0.42, 1.08, toon) + ndotl * 0.14;

    // 邊緣輪廓光（Rim Light）
    let view_dir = normalize(vec3<f32>(0.0, in.world_pos.y, 4.0) - in.world_pos);
    let rim = pow(1.0 - max(dot(n, view_dir), 0.0), 2.6) * 0.38;

    let lit = albedo.rgb * key + camera.rim_color.rgb * rim;
    return vec4<f32>(clamp(lit, vec3<f32>(0.0), vec3<f32>(1.0)), albedo.a);
}
"#;

/// GPU 頂點格式（與 WGSL `VertexIn` 完全對齊）
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Vertex3D {
    pos: [f32; 3],
    normal: [f32; 3],
    uv: [f32; 2],
    color: [f32; 4],
    joint_ids: [u32; 4],
    weights: [f32; 4],
}

/// 相機與全域打光 Uniform
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct CameraUniform {
    view_proj: [[f32; 4]; 4],
    light_dir: [f32; 4],
    rim_color: [f32; 4],
}

/// 材質 Uniform
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct MaterialUniform {
    base_color: [f32; 4],
    alpha_cutoff: f32,
    use_texture: f32,
    _pad0: f32,
    _pad1: f32,
}

/// 節點基礎變換與階層關係
#[derive(Clone)]
struct RigNode {
    name: String,
    parent: Option<usize>,
    rest_translation: Vec3,
    rest_rotation: Quat,
    rest_scale: Vec3,
}

/// 標準人形骨骼節點索引對照表
#[derive(Default, Clone, Copy)]
struct HumanoidBones {
    hips: Option<usize>,
    spine: Option<usize>,
    chest: Option<usize>,
    neck: Option<usize>,
    head: Option<usize>,
    left_upper_arm: Option<usize>,
    left_lower_arm: Option<usize>,
    left_hand: Option<usize>,
    right_upper_arm: Option<usize>,
    right_lower_arm: Option<usize>,
    right_hand: Option<usize>,
    left_upper_leg: Option<usize>,
    left_lower_leg: Option<usize>,
    right_upper_leg: Option<usize>,
    right_lower_leg: Option<usize>,
}

/// GPU 網格圖元
struct GpuPrimitive {
    vertex_buffer: wgpu::Buffer,
    index_buffer: wgpu::Buffer,
    index_count: u32,
    material_bind_group: wgpu::BindGroup,
    alpha_blend: bool,
    double_sided: bool,
    /// 若無蒙皮（靜態節點網格），記錄所屬節點索引作為剛體跟隨
    rigid_node: Option<usize>,
    /// 是否屬於頭部網格（開啟「保留本人真實頭部」時自動隱藏）
    is_head: bool,
}

/// 已載入至 GPU 的完整 3D 模型與骨架
struct GpuModel {
    name: String,
    nodes: Vec<RigNode>,
    /// 拓樸排序後的節點更新順序（父節點必在子節點之前）
    topo_order: Vec<usize>,
    /// 靜止姿態下的全域矩陣與旋轉
    rest_world_mats: Vec<Mat4>,
    rest_world_rots: Vec<Quat>,
    /// 蒙皮關節節點索引與逆綁定矩陣
    skin_joints: Vec<usize>,
    inverse_bind_matrices: Vec<Mat4>,
    humanoid: HumanoidBones,
    primitives: Vec<GpuPrimitive>,
    /// 角色上半身視角中心（Y）與建議相機距離
    focus_y: f32,
    camera_dist: f32,
    /// 角色正面朝向（+1.0 表示面向 +Z，-1.0 表示面向 -Z 如 VRM 0.x）
    facing_z: f32,
    /// 角色身高比例基準（用於位移縮放）
    body_scale: f32,
}

/// 3D 虛擬角色離線渲染器
pub struct Avatar3DRenderer {
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline_opaque: wgpu::RenderPipeline,
    pipeline_opaque_ds: wgpu::RenderPipeline,
    pipeline_blend: wgpu::RenderPipeline,
    material_bind_group_layout: wgpu::BindGroupLayout,
    camera_buffer: wgpu::Buffer,
    joints_buffer: wgpu::Buffer,
    global_bind_group: wgpu::BindGroup,
    color_tex: wgpu::Texture,
    color_view: wgpu::TextureView,
    depth_view: wgpu::TextureView,
    readback_buffer: wgpu::Buffer,
    white_tex_view: wgpu::TextureView,
    sampler: wgpu::Sampler,
    model: GpuModel,
    frame_rgba: Vec<u8>,
    projected_pose: AvatarPoseInput,
    smooth_root_offset: Vec3,
    smooth_head_rot: Vec3,
    smooth_size_scale: f32,
}

impl Avatar3DRenderer {
    /// 初始化無頭（Headless）`wgpu` 渲染管線與內建 3D 虛擬角色
    pub fn new() -> Result<Self, String> {
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor::default());
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: None,
            force_fallback_adapter: false,
        }))
        .ok_or_else(|| "無法取得支援 wgpu 離線渲染的顯示卡介面".to_string())?;

        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default(), None))
                .map_err(|e| format!("建立 wgpu Device 失敗：{}", e))?;

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("avatar_3d_shader"),
            source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(SHADER_WGSL)),
        });

        let global_bind_group_layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("avatar_3d_global_bgl"),
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: None,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 1,
                        visibility: wgpu::ShaderStages::VERTEX,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Storage { read_only: true },
                            has_dynamic_offset: false,
                            min_binding_size: None,
                        },
                        count: None,
                    },
                ],
            });

        let material_bind_group_layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("avatar_3d_material_bgl"),
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: None,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 1,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Texture {
                            sample_type: wgpu::TextureSampleType::Float { filterable: true },
                            view_dimension: wgpu::TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 2,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                        count: None,
                    },
                ],
            });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("avatar_3d_pipeline_layout"),
            bind_group_layouts: &[&global_bind_group_layout, &material_bind_group_layout],
            push_constant_ranges: &[],
        });

        let pipeline_opaque =
            Self::create_pipeline(&device, &pipeline_layout, &shader, false, false);
        let pipeline_opaque_ds =
            Self::create_pipeline(&device, &pipeline_layout, &shader, false, true);
        let pipeline_blend =
            Self::create_pipeline(&device, &pipeline_layout, &shader, true, true);

        let camera_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("avatar_3d_camera"),
            contents: bytemuck::bytes_of(&CameraUniform {
                view_proj: Mat4::IDENTITY.to_cols_array_2d(),
                light_dir: [0.4, 0.8, 0.6, 0.0],
                rim_color: [0.35, 0.72, 1.0, 1.0],
            }),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });

        let init_joints = vec![Mat4::IDENTITY.to_cols_array_2d(); MAX_JOINTS];
        let joints_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("avatar_3d_joints"),
            contents: bytemuck::cast_slice(&init_joints),
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        });

        let global_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("avatar_3d_global_bg"),
            layout: &global_bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: camera_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: joints_buffer.as_entire_binding(),
                },
            ],
        });

        let color_tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("avatar_3d_color_rt"),
            size: wgpu::Extent3d {
                width: VCAM_WIDTH as u32,
                height: VCAM_HEIGHT as u32,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let color_view = color_tex.create_view(&wgpu::TextureViewDescriptor::default());

        let depth_tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("avatar_3d_depth"),
            size: wgpu::Extent3d {
                width: VCAM_WIDTH as u32,
                height: VCAM_HEIGHT as u32,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Depth32Float,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        let depth_view = depth_tex.create_view(&wgpu::TextureViewDescriptor::default());

        let readback_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("avatar_3d_readback"),
            size: (VCAM_WIDTH * VCAM_HEIGHT * 4) as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });

        let white_tex = Self::upload_rgba_texture(&device, &queue, 1, 1, &[255, 255, 255, 255]);
        let white_tex_view = white_tex.create_view(&wgpu::TextureViewDescriptor::default());
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("avatar_3d_sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::FilterMode::Linear,
            address_mode_u: wgpu::AddressMode::Repeat,
            address_mode_v: wgpu::AddressMode::Repeat,
            ..Default::default()
        });

        let model = Self::build_builtin_model_by_kind(
            Builtin3DModelKind::CyberGuardian,
            &device,
            &material_bind_group_layout,
            &white_tex_view,
            &sampler,
        );

        Ok(Self {
            device,
            queue,
            pipeline_opaque,
            pipeline_opaque_ds,
            pipeline_blend,
            material_bind_group_layout,
            camera_buffer,
            joints_buffer,
            global_bind_group,
            color_tex,
            color_view,
            depth_view,
            readback_buffer,
            white_tex_view,
            sampler,
            model,
            frame_rgba: vec![0u8; VCAM_WIDTH * VCAM_HEIGHT * 4],
            projected_pose: AvatarPoseInput::default(),
            smooth_root_offset: Vec3::ZERO,
            smooth_head_rot: Vec3::ZERO,
            smooth_size_scale: 1.0,
        })
    }

    /// 建立特定混合與雙面剔除設定的 `wgpu` 渲染管線
    fn create_pipeline(
        device: &wgpu::Device,
        layout: &wgpu::PipelineLayout,
        shader: &wgpu::ShaderModule,
        alpha_blend: bool,
        double_sided: bool,
    ) -> wgpu::RenderPipeline {
        let vertex_attrs = wgpu::vertex_attr_array![
            0 => Float32x3,
            1 => Float32x3,
            2 => Float32x2,
            3 => Float32x4,
            4 => Uint32x4,
            5 => Float32x4
        ];
        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("avatar_3d_pipeline"),
            layout: Some(layout),
            vertex: wgpu::VertexState {
                module: shader,
                entry_point: Some("vs_main"),
                buffers: &[wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<Vertex3D>() as wgpu::BufferAddress,
                    step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &vertex_attrs,
                }],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    blend: Some(if alpha_blend {
                        wgpu::BlendState::ALPHA_BLENDING
                    } else {
                        wgpu::BlendState::REPLACE
                    }),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                strip_index_format: None,
                front_face: wgpu::FrontFace::Ccw,
                cull_mode: if double_sided {
                    None
                } else {
                    Some(wgpu::Face::Back)
                },
                polygon_mode: wgpu::PolygonMode::Fill,
                unclipped_depth: false,
                conservative: false,
            },
            depth_stencil: Some(wgpu::DepthStencilState {
                format: wgpu::TextureFormat::Depth32Float,
                depth_write_enabled: !alpha_blend,
                depth_compare: wgpu::CompareFunction::LessEqual,
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            }),
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        })
    }

    /// 上傳 RGBA8 貼圖至 GPU
    fn upload_rgba_texture(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> wgpu::Texture {
        let tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("avatar_3d_tex"),
            size: wgpu::Extent3d {
                width: width.max(1),
                height: height.max(1),
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(width.max(1) * 4),
                rows_per_image: Some(height.max(1)),
            },
            wgpu::Extent3d {
                width: width.max(1),
                height: height.max(1),
                depth_or_array_layers: 1,
            },
        );
        tex
    }

    /// 建立材質 BindGroup
    fn create_material_bind_group(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        tex_view: &wgpu::TextureView,
        sampler: &wgpu::Sampler,
        base_color: [f32; 4],
        alpha_cutoff: f32,
        use_texture: bool,
    ) -> wgpu::BindGroup {
        let mat_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("avatar_3d_mat_uniform"),
            contents: bytemuck::bytes_of(&MaterialUniform {
                base_color,
                alpha_cutoff,
                use_texture: if use_texture { 1.0 } else { 0.0 },
                _pad0: 0.0,
                _pad1: 0.0,
            }),
            usage: wgpu::BufferUsages::UNIFORM,
        });
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("avatar_3d_mat_bg"),
            layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: mat_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(tex_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(sampler),
                },
            ],
        })
    }

    /// 切換回指定的內建 3D 虛擬角色
    pub fn load_builtin_model(&mut self, kind: Builtin3DModelKind) {
        self.model = Self::build_builtin_model_by_kind(
            kind,
            &self.device,
            &self.material_bind_group_layout,
            &self.white_tex_view,
            &self.sampler,
        );
    }

    /// 依指定款式建構內建 3D 模型
    fn build_builtin_model_by_kind(
        kind: Builtin3DModelKind,
        device: &wgpu::Device,
        mat_layout: &wgpu::BindGroupLayout,
        white_view: &wgpu::TextureView,
        sampler: &wgpu::Sampler,
    ) -> GpuModel {
        match kind {
            Builtin3DModelKind::CyberGuardian => {
                Self::build_builtin_cyber_guardian_model(device, mat_layout, white_view, sampler)
            }
            Builtin3DModelKind::GundamStyle => {
                Self::build_builtin_gundam_model(device, mat_layout, white_view, sampler)
            }
            Builtin3DModelKind::Kenshiro => {
                Self::build_builtin_kenshiro_model(device, mat_layout, white_view, sampler)
            }
            Builtin3DModelKind::ClassicMecha => {
                Self::build_builtin_mecha_model(device, mat_layout, white_view, sampler)
            }
        }
    }

    /// 取得目前載入的 3D 模型資訊摘要
    pub fn model_summary(&self) -> String {
        format!(
            "{}（{} 個網格、{} 根骨骼）",
            self.model.name,
            self.model.primitives.len(),
            self.model.skin_joints.len()
        )
    }

    /// 從檔案載入 `.vrm` 或 `.glb` 模型並解析人形骨骼與貼圖
    pub fn load_vrm_or_glb(&mut self, path: &Path) -> Result<String, String> {
        let (doc, buffers, images) = gltf::import(path)
            .map_err(|e| format!("無法解析 VRM/GLB 模型：{}", e))?;

        let node_count = doc.nodes().len();
        if node_count == 0 {
            return Err("模型中不包含任何節點".to_string());
        }

        let mut parents = vec![None; node_count];
        let mut nodes = Vec::with_capacity(node_count);
        for node in doc.nodes() {
            for child in node.children() {
                parents[child.index()] = Some(node.index());
            }
            let (t, r, s) = node.transform().decomposed();
            nodes.push(RigNode {
                name: node.name().unwrap_or("").to_string(),
                parent: None,
                rest_translation: Vec3::from_array(t),
                rest_rotation: Quat::from_array(r).normalize(),
                rest_scale: Vec3::from_array(s),
            });
        }
        for (i, p) in parents.into_iter().enumerate() {
            nodes[i].parent = p;
        }

        let topo_order = Self::compute_topo_order(&nodes);
        let (rest_world_mats, rest_world_rots) = Self::compute_world_transforms(&nodes, &topo_order, &[]);

        // 解析 VRM 0.x / VRM 1.0 人形骨骼，或退回通用 GLB 名稱推斷
        let (humanoid, facing_z) = Self::parse_humanoid_bones(&doc, &nodes);

        // 上傳所有 glTF 內嵌貼圖
        let mut tex_views = Vec::with_capacity(images.len());
        for img in &images {
            let rgba_bytes = Self::convert_gltf_image_to_rgba(img);
            let tex = Self::upload_rgba_texture(
                &self.device,
                &self.queue,
                img.width,
                img.height,
                &rgba_bytes,
            );
            tex_views.push(tex.create_view(&wgpu::TextureViewDescriptor::default()));
        }

        // 收集第一個 Skin（若模型包含多個 Skin 則取關節最多者）
        let mut skin_joints = Vec::new();
        let mut inverse_bind_matrices = Vec::new();
        if let Some(best_skin) = doc.skins().max_by_key(|s| s.joints().len()) {
            skin_joints = best_skin.joints().map(|j| j.index()).collect();
            let reader = best_skin.reader(|buf| Some(&buffers[buf.index()]));
            if let Some(ibm_iter) = reader.read_inverse_bind_matrices() {
                inverse_bind_matrices = ibm_iter.map(|m| Mat4::from_cols_array_2d(&m)).collect();
            }
            while inverse_bind_matrices.len() < skin_joints.len() {
                let j_idx = skin_joints[inverse_bind_matrices.len()];
                inverse_bind_matrices.push(rest_world_mats[j_idx].inverse());
            }
        }

        // 建立所有圖元並計算模型包圍盒
        let mut primitives = Vec::new();
        let mut min_pt = Vec3::splat(f32::INFINITY);
        let mut max_pt = Vec3::splat(f32::NEG_INFINITY);

        for node in doc.nodes() {
            let Some(mesh) = node.mesh() else { continue };
            let is_skinned = node.skin().is_some() && !skin_joints.is_empty();
            let rigid_node = if is_skinned { None } else { Some(node.index()) };
            let node_world = rest_world_mats[node.index()];

            for prim in mesh.primitives() {
                if prim.mode() != gltf::mesh::Mode::Triangles {
                    continue;
                }
                let reader = prim.reader(|buf| Some(&buffers[buf.index()]));
                let Some(positions) = reader.read_positions() else {
                    continue;
                };
                let pos_vec: Vec<[f32; 3]> = positions.collect();
                if pos_vec.is_empty() {
                    continue;
                }

                let norm_vec: Vec<[f32; 3]> = reader
                    .read_normals()
                    .map(|it| it.collect())
                    .unwrap_or_else(|| vec![[0.0, 1.0, 0.0]; pos_vec.len()]);
                let uv_vec: Vec<[f32; 2]> = reader
                    .read_tex_coords(0)
                    .map(|tc| tc.into_f32().collect())
                    .unwrap_or_else(|| vec![[0.0, 0.0]; pos_vec.len()]);
                let col_vec: Vec<[f32; 4]> = reader
                    .read_colors(0)
                    .map(|c| c.into_rgba_f32().collect())
                    .unwrap_or_else(|| vec![[1.0, 1.0, 1.0, 1.0]; pos_vec.len()]);
                let joint_vec: Vec<[u16; 4]> = reader
                    .read_joints(0)
                    .map(|j| j.into_u16().collect())
                    .unwrap_or_else(|| vec![[0, 0, 0, 0]; pos_vec.len()]);
                let weight_vec: Vec<[f32; 4]> = reader
                    .read_weights(0)
                    .map(|w| w.into_f32().collect())
                    .unwrap_or_else(|| vec![[0.0, 0.0, 0.0, 0.0]; pos_vec.len()]);

                let mut verts = Vec::with_capacity(pos_vec.len());
                for i in 0..pos_vec.len() {
                    let p = Vec3::from_array(pos_vec[i]);
                    let wp = if is_skinned { p } else { node_world.transform_point3(p) };
                    min_pt = min_pt.min(wp);
                    max_pt = max_pt.max(wp);

                    let j = joint_vec.get(i).copied().unwrap_or([0, 0, 0, 0]);
                    let w = if is_skinned {
                        weight_vec.get(i).copied().unwrap_or([1.0, 0.0, 0.0, 0.0])
                    } else {
                        [0.0, 0.0, 0.0, 0.0]
                    };
                    verts.push(Vertex3D {
                        pos: pos_vec[i],
                        normal: norm_vec.get(i).copied().unwrap_or([0.0, 1.0, 0.0]),
                        uv: uv_vec.get(i).copied().unwrap_or([0.0, 0.0]),
                        color: col_vec.get(i).copied().unwrap_or([1.0, 1.0, 1.0, 1.0]),
                        joint_ids: [j[0] as u32, j[1] as u32, j[2] as u32, j[3] as u32],
                        weights: w,
                    });
                }

                let indices: Vec<u32> = reader
                    .read_indices()
                    .map(|idx| idx.into_u32().collect())
                    .unwrap_or_else(|| (0..verts.len() as u32).collect());
                if indices.is_empty() {
                    continue;
                }

                let mat = prim.material();
                let pbr = mat.pbr_metallic_roughness();
                let base_color = pbr.base_color_factor();
                let tex_info = pbr.base_color_texture();
                let tex_view = tex_info
                    .as_ref()
                    .and_then(|info| tex_views.get(info.texture().source().index()))
                    .unwrap_or(&self.white_tex_view);
                let alpha_cutoff = match mat.alpha_mode() {
                    gltf::material::AlphaMode::Mask => mat.alpha_cutoff().unwrap_or(0.5),
                    _ => 0.0,
                };
                let alpha_blend = mat.alpha_mode() == gltf::material::AlphaMode::Blend;

                let vertex_buffer =
                    self.device
                        .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                            label: Some("vrm_vb"),
                            contents: bytemuck::cast_slice(&verts),
                            usage: wgpu::BufferUsages::VERTEX,
                        });
                let index_buffer =
                    self.device
                        .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                            label: Some("vrm_ib"),
                            contents: bytemuck::cast_slice(&indices),
                            usage: wgpu::BufferUsages::INDEX,
                        });
                let material_bind_group = Self::create_material_bind_group(
                    &self.device,
                    &self.material_bind_group_layout,
                    tex_view,
                    &self.sampler,
                    base_color,
                    alpha_cutoff,
                    tex_info.is_some(),
                );

                primitives.push(GpuPrimitive {
                    vertex_buffer,
                    index_buffer,
                    index_count: indices.len() as u32,
                    material_bind_group,
                    alpha_blend,
                    double_sided: mat.double_sided(),
                    rigid_node,
                    is_head: rigid_node.is_some() && rigid_node == humanoid.head,
                });
            }
        }

        if primitives.is_empty() {
            return Err("模型中找不到可渲染的三角網格".to_string());
        }

        // 依頭骨／胸骨或包圍盒自動對準視訊上半身鏡頭（與真人視訊構圖一致）
        let height = (max_pt.y - min_pt.y).max(0.2);
        let focus_y = if let (Some(h), Some(c)) = (humanoid.head, humanoid.chest.or(humanoid.spine))
        {
            let hy = rest_world_mats[h].w_axis.y;
            let cy = rest_world_mats[c].w_axis.y;
            (hy * 0.35 + cy * 0.65).clamp(min_pt.y, max_pt.y)
        } else {
            min_pt.y + height * 0.76
        };
        let camera_dist = (height * 0.92).max(0.45);
        let model_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("3D 模型")
            .to_string();

        self.model = GpuModel {
            name: model_name,
            nodes,
            topo_order,
            rest_world_mats,
            rest_world_rots,
            skin_joints,
            inverse_bind_matrices,
            humanoid,
            primitives,
            focus_y,
            camera_dist,
            facing_z,
            body_scale: height,
        };
        self.smooth_root_offset = Vec3::ZERO;
        self.smooth_head_rot = Vec3::ZERO;

        Ok(format!("✓ 已載入 {}", self.model_summary()))
    }

    /// 取得最近一次 3D 渲染出的 RGBA8 透明背景影格緩衝
    pub fn last_frame_rgba(&self) -> &[u8] {
        &self.frame_rgba
    }

    /// 取得最近一次 3D 角色關節投影至 640×480 畫面的 2D 座標（供光劍／拳套等特效對齊手部）
    pub fn projected_pose(&self) -> AvatarPoseInput {
        self.projected_pose
    }

    /// 計算當幀骨骼姿態並透過 `wgpu` 離線渲染為 640×480 RGBA8 透明背景影像
    pub fn render_rgba(
        &mut self,
        pose: &AvatarPoseInput,
        hand_gesture: Option<&str>,
        hide_head: bool,
        body_scale: f32,
        body_y_offset_px: f32,
        time_sec: f32,
    ) -> Option<&[u8]> {
        // 先計算動態相機距離（精準鎖定上半身構圖與肩寬比例，並套用使用者「身體大小」微調）
        let target_scale = if pose.shoulder_width_px > 20.0 {
            (pose.shoulder_width_px / 145.0).clamp(0.75, 1.38)
        } else {
            1.0
        };
        self.smooth_size_scale = self.smooth_size_scale * 0.85 + target_scale * 0.15;
        let dyn_dist =
            (self.model.camera_dist / self.smooth_size_scale) / body_scale.clamp(0.5, 2.0);

        // 1. 根據 2D 骨架關節計算每根人形骨骼的旋轉與根節點對齊位移
        let local_overrides =
            self.compute_pose_overrides(pose, dyn_dist, body_y_offset_px, time_sec);
        let (world_mats, _) = Self::compute_world_transforms(
            &self.model.nodes,
            &self.model.topo_order,
            &local_overrides,
        );

        let mut joint_palette = vec![Mat4::IDENTITY.to_cols_array_2d(); MAX_JOINTS];
        let head_node = self.model.humanoid.head;
        for (slot, &node_idx) in self.model.skin_joints.iter().take(MAX_JOINTS).enumerate() {
            let ibm = self.model.inverse_bind_matrices[slot];
            let mut m = world_mats[node_idx] * ibm;
            if hide_head && Some(node_idx) == head_node {
                // 對於外部未拆頭網格的 VRM/GLB，保留本人頭部時亦將 3D 頭骨縮至極小
                m = world_mats[node_idx]
                    * Mat4::from_scale(Vec3::splat(0.001))
                    * ibm;
            }
            joint_palette[slot] = m.to_cols_array_2d();
        }
        self.queue
            .write_buffer(&self.joints_buffer, 0, bytemuck::cast_slice(&joint_palette));

        // 2. 設定透視投影與三點打光
        let aspect = VCAM_WIDTH as f32 / VCAM_HEIGHT as f32;
        let proj = Mat4::perspective_rh(38.0_f32.to_radians(), aspect, 0.05, 50.0);
        let cam_pos = Vec3::new(
            0.0,
            self.model.focus_y + self.model.body_scale * 0.015,
            self.model.facing_z * dyn_dist,
        );
        let view = Mat4::look_at_rh(
            cam_pos,
            Vec3::new(0.0, self.model.focus_y, 0.0),
            Vec3::Y,
        );
        let view_proj = proj * view;
        // 投影 3D 骨骼關節至 640×480 畫面座標，使光劍／拳套／波動拳等特效精準貼合 3D 角色手部
        let proj_bone = |bone_opt: Option<usize>| -> Option<(f32, f32)> {
            let idx = bone_opt?;
            let clip = view_proj * world_mats.get(idx)?.w_axis;
            if clip.w.abs() < 1e-4 {
                return None;
            }
            let ndc = clip.truncate() / clip.w;
            let px = (ndc.x * 0.5 + 0.5) * VCAM_WIDTH as f32;
            let py = (0.5 - ndc.y * 0.5) * VCAM_HEIGHT as f32;
            Some((px, py))
        };
        let hb = &self.model.humanoid;
        let sl_2d = proj_bone(hb.left_upper_arm);
        let sr_2d = proj_bone(hb.right_upper_arm);
        let sw_2d = match (sl_2d, sr_2d) {
            (Some(a), Some(b)) => ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt(),
            _ => pose.shoulder_width_px,
        };
        self.projected_pose = AvatarPoseInput {
            head_px: proj_bone(hb.head).or(pose.head_px),
            shoulder_center_px: proj_bone(hb.chest.or(hb.spine)).or(pose.shoulder_center_px),
            shoulder_left_px: sl_2d.or(pose.shoulder_left_px),
            shoulder_right_px: sr_2d.or(pose.shoulder_right_px),
            elbow_left_px: proj_bone(hb.left_lower_arm).or(pose.elbow_left_px),
            elbow_right_px: proj_bone(hb.right_lower_arm).or(pose.elbow_right_px),
            hand_left_px: proj_bone(hb.left_hand).or(pose.hand_left_px),
            hand_right_px: proj_bone(hb.right_hand).or(pose.hand_right_px),
            hip_center_px: proj_bone(hb.hips).or(pose.hip_center_px),
            shoulder_width_px: sw_2d,
        };

        let rim = match hand_gesture {
            Some(g) if g.contains("✌️") || g.contains("🤟") => [1.0, 0.42, 0.72, 1.0],
            Some(g) if g.contains("👍") => [1.0, 0.85, 0.28, 1.0],
            _ => [0.35, 0.75, 1.0, 1.0],
        };
        let cam_uniform = CameraUniform {
            view_proj: view_proj.to_cols_array_2d(),
            light_dir: [
                0.35,
                0.75,
                0.55 * self.model.facing_z,
                0.0,
            ],
            rim_color: rim,
        };
        self.queue
            .write_buffer(&self.camera_buffer, 0, bytemuck::bytes_of(&cam_uniform));

        // 3. 錄製 RenderPass（先不透明後透明混合）並複製至 Readback Buffer
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("avatar_3d_encoder"),
            });

        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("avatar_3d_pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &self.color_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &self.depth_view,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(1.0),
                        store: wgpu::StoreOp::Discard,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            pass.set_bind_group(0, &self.global_bind_group, &[]);

            for is_blend_pass in [false, true] {
                for prim in &self.model.primitives {
                    if prim.alpha_blend != is_blend_pass || (hide_head && prim.is_head) {
                        continue;
                    }
                    // 若為無蒙皮剛體網格，暫時寫入 slot 0 的剛體變換不適用，僅對有蒙皮網格套用
                    let _ = prim.rigid_node;
                    let pipeline = if prim.alpha_blend {
                        &self.pipeline_blend
                    } else if prim.double_sided {
                        &self.pipeline_opaque_ds
                    } else {
                        &self.pipeline_opaque
                    };
                    pass.set_pipeline(pipeline);
                    pass.set_bind_group(1, &prim.material_bind_group, &[]);
                    pass.set_vertex_buffer(0, prim.vertex_buffer.slice(..));
                    pass.set_index_buffer(prim.index_buffer.slice(..), wgpu::IndexFormat::Uint32);
                    pass.draw_indexed(0..prim.index_count, 0, 0..1);
                }
            }
        }

        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &self.color_tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &self.readback_buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some((VCAM_WIDTH * 4) as u32),
                    rows_per_image: Some(VCAM_HEIGHT as u32),
                },
            },
            wgpu::Extent3d {
                width: VCAM_WIDTH as u32,
                height: VCAM_HEIGHT as u32,
                depth_or_array_layers: 1,
            },
        );
        self.queue.submit(Some(encoder.finish()));

        // 4. 同步映射回讀 RGBA8 像素至 CPU 緩衝
        let slice = self.readback_buffer.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |res| {
            let _ = tx.send(res);
        });
        self.device.poll(wgpu::Maintain::Wait);
        match rx.recv() {
            Ok(Ok(())) => {
                let data = slice.get_mapped_range();
                let len = self.frame_rgba.len().min(data.len());
                self.frame_rgba[..len].copy_from_slice(&data[..len]);
                drop(data);
                self.readback_buffer.unmap();
                Some(self.frame_rgba.as_slice())
            }
            _ => {
                self.readback_buffer.unmap();
                None
            }
        }
    }

    /// 計算由 `AvatarPoseInput` 映射到 3D 骨骼的局部覆寫變換清單（精準對齊肩膀畫面位置並支援 Y 軸微調）
    fn compute_pose_overrides(
        &mut self,
        pose: &AvatarPoseInput,
        dyn_dist: f32,
        body_y_offset_px: f32,
        time_sec: f32,
    ) -> Vec<Option<(Vec3, Quat)>> {
        let mut overrides = vec![None; self.model.nodes.len()];
        let h = &self.model.humanoid;
        let fz = self.model.facing_z;
        let scale = self.model.body_scale;

        // 依目前透視投影視錐精準計算世界座標偏移，使 3D 胸肩與真人肩膀重合
        let visible_h = 2.0 * dyn_dist * 19.0_f32.to_radians().tan();
        let visible_w = visible_h * (VCAM_WIDTH as f32 / VCAM_HEIGHT as f32);
        let breath = (time_sec * 2.1).sin() * 0.005 * scale;
        let user_dy_world = -(body_y_offset_px.clamp(-120.0, 120.0) / VCAM_HEIGHT as f32) * visible_h;
        let target_root = if let Some((sx, sy)) = pose.shoulder_center_px {
            let wx = ((sx - 320.0) / VCAM_WIDTH as f32) * visible_w * fz;
            let wy = ((255.0 - sy) / VCAM_HEIGHT as f32) * visible_h;
            Vec3::new(
                wx.clamp(-0.45, 0.45),
                wy.clamp(-0.32, 0.32) + user_dy_world + breath,
                0.0,
            )
        } else {
            Vec3::new(0.0, user_dy_world + breath, 0.0)
        };
        self.smooth_root_offset = self.smooth_root_offset.lerp(target_root, 0.25);

        if let Some(hips) = h.hips {
            let rest_t = self.model.nodes[hips].rest_translation;
            let rest_r = self.model.nodes[hips].rest_rotation;
            overrides[hips] = Some((rest_t + self.smooth_root_offset, rest_r));
        }

        // 軀幹與頭部傾角（由雙肩傾斜與頭部相對偏移推估）
        let mut spine_roll = 0.0f32;
        if let (Some((slx, sly)), Some((srx, sry))) = (pose.shoulder_left_px, pose.shoulder_right_px)
        {
            let dx = (srx - slx).abs().max(24.0);
            spine_roll = ((sry - sly) / dx).clamp(-0.45, 0.45) * 0.55;
        }
        let (mut head_yaw, mut head_pitch) = ((time_sec * 0.9).sin() * 0.04, 0.0);
        if let (Some((hx, hy)), Some((sx, sy))) = (pose.head_px, pose.shoulder_center_px) {
            let sw = pose.shoulder_width_px.max(60.0);
            head_yaw = ((hx - sx) / sw).clamp(-0.6, 0.6) * 0.85 * fz;
            let rel_y = ((sy - hy) / sw).clamp(0.25, 1.35);
            head_pitch = ((rel_y - 0.72) * 0.7).clamp(-0.45, 0.45) * fz;
        }
        self.smooth_head_rot = self
            .smooth_head_rot
            .lerp(Vec3::new(head_pitch, head_yaw, spine_roll), 0.28);

        if let Some(spine) = h.spine {
            let n = &self.model.nodes[spine];
            let delta = Quat::from_rotation_z(self.smooth_head_rot.z * 0.5 * fz);
            overrides[spine] = Some((n.rest_translation, n.rest_rotation * delta));
        }
        if let Some(chest) = h.chest {
            let n = &self.model.nodes[chest];
            let delta = Quat::from_rotation_z(self.smooth_head_rot.z * 0.5 * fz);
            overrides[chest] = Some((n.rest_translation, n.rest_rotation * delta));
        }
        if let Some(head) = h.head {
            let n = &self.model.nodes[head];
            let delta = Quat::from_euler(
                glam::EulerRot::YXZ,
                self.smooth_head_rot.y,
                self.smooth_head_rot.x,
                self.smooth_head_rot.z * 0.4 * fz,
            );
            overrides[head] = Some((n.rest_translation, n.rest_rotation * delta));
        }

        // 先依據軀幹更新世界矩陣，再對四肢做最短弧重定向
        let (mut world_mats, mut world_rots) = Self::compute_world_transforms(
            &self.model.nodes,
            &self.model.topo_order,
            &overrides,
        );

        // 左上臂 -> 左前臂 -> 左手
        Self::retarget_limb_segment(
            &self.model,
            &mut overrides,
            &mut world_mats,
            &mut world_rots,
            h.left_upper_arm,
            h.left_lower_arm,
            pose.shoulder_left_px,
            pose.elbow_left_px,
            Vec3::new(-0.35, -0.92, 0.12 * fz),
            fz,
        );
        Self::retarget_limb_segment(
            &self.model,
            &mut overrides,
            &mut world_mats,
            &mut world_rots,
            h.left_lower_arm,
            h.left_hand,
            pose.elbow_left_px,
            pose.hand_left_px,
            Vec3::new(-0.18, -0.95, 0.25 * fz),
            fz,
        );

        // 右上臂 -> 右前臂 -> 右手
        Self::retarget_limb_segment(
            &self.model,
            &mut overrides,
            &mut world_mats,
            &mut world_rots,
            h.right_upper_arm,
            h.right_lower_arm,
            pose.shoulder_right_px,
            pose.elbow_right_px,
            Vec3::new(0.35, -0.92, 0.12 * fz),
            fz,
        );
        Self::retarget_limb_segment(
            &self.model,
            &mut overrides,
            &mut world_mats,
            &mut world_rots,
            h.right_lower_arm,
            h.right_hand,
            pose.elbow_right_px,
            pose.hand_right_px,
            Vec3::new(0.18, -0.95, 0.25 * fz),
            fz,
        );

        overrides
    }

    /// 單節肢體骨骼（上臂或前臂）最短弧旋轉計算並即時更新子孫世界矩陣
    #[allow(clippy::too_many_arguments)]
    fn retarget_limb_segment(
        model: &GpuModel,
        overrides: &mut [Option<(Vec3, Quat)>],
        world_mats: &mut Vec<Mat4>,
        world_rots: &mut Vec<Quat>,
        bone_opt: Option<usize>,
        child_opt: Option<usize>,
        p_start: Option<(f32, f32)>,
        p_end: Option<(f32, f32)>,
        idle_dir: Vec3,
        facing_z: f32,
    ) {
        let (Some(bone), Some(child)) = (bone_opt, child_opt) else {
            return;
        };
        let rest_dir = (model.rest_world_mats[child].w_axis.truncate()
            - model.rest_world_mats[bone].w_axis.truncate())
        .normalize_or(Vec3::NEG_Y);

        let target_dir = if let (Some((x0, y0)), Some((x1, y1))) = (p_start, p_end) {
            let dx = ((x1 - x0) / 140.0) * facing_z;
            let dy = (y0 - y1) / 140.0;
            let len2d = (dx * dx + dy * dy).sqrt();
            if len2d < 0.04 {
                idle_dir.normalize()
            } else {
                // 當 2D 投影縮短時補上適度朝鏡頭前伸的 Z 深度，讓舉手／比讚更立體
                let dz = (1.0 - len2d.min(1.0)) * 0.55 * facing_z + 0.18 * facing_z;
                Vec3::new(dx, dy, dz).normalize()
            }
        } else {
            idle_dir.normalize()
        };

        let world_delta = Quat::from_rotation_arc(rest_dir, target_dir);
        let parent_rot = model.nodes[bone]
            .parent
            .map(|p| world_rots[p])
            .unwrap_or(Quat::IDENTITY);
        let desired_world_rot = world_delta * model.rest_world_rots[bone];
        let local_rot = (parent_rot.inverse() * desired_world_rot).normalize();
        overrides[bone] = Some((model.nodes[bone].rest_translation, local_rot));

        let (new_mats, new_rots) =
            Self::compute_world_transforms(&model.nodes, &model.topo_order, overrides);
        *world_mats = new_mats;
        *world_rots = new_rots;
    }

    /// 產生拓樸排序（保證父節點先於子節點）
    fn compute_topo_order(nodes: &[RigNode]) -> Vec<usize> {
        let mut visited = vec![false; nodes.len()];
        let mut order = Vec::with_capacity(nodes.len());
        fn visit(i: usize, nodes: &[RigNode], visited: &mut [bool], order: &mut Vec<usize>) {
            if visited[i] {
                return;
            }
            if let Some(p) = nodes[i].parent {
                visit(p, nodes, visited, order);
            }
            visited[i] = true;
            order.push(i);
        }
        for i in 0..nodes.len() {
            visit(i, nodes, &mut visited, &mut order);
        }
        order
    }

    /// 計算所有節點的世界矩陣與世界旋轉
    fn compute_world_transforms(
        nodes: &[RigNode],
        topo_order: &[usize],
        overrides: &[Option<(Vec3, Quat)>],
    ) -> (Vec<Mat4>, Vec<Quat>) {
        let mut mats = vec![Mat4::IDENTITY; nodes.len()];
        let mut rots = vec![Quat::IDENTITY; nodes.len()];
        for &idx in topo_order {
            let n = &nodes[idx];
            let (t, r) = overrides
                .get(idx)
                .and_then(|o| *o)
                .unwrap_or((n.rest_translation, n.rest_rotation));
            let local_m = Mat4::from_scale_rotation_translation(n.rest_scale, r, t);
            if let Some(p) = n.parent {
                mats[idx] = mats[p] * local_m;
                rots[idx] = (rots[p] * r).normalize();
            } else {
                mats[idx] = local_m;
                rots[idx] = r.normalize();
            }
        }
        (mats, rots)
    }

    /// 解析 VRM 0.x / VRM 1.0 人形骨骼 JSON，若無則依節點名稱啟發式比對
    fn parse_humanoid_bones(doc: &gltf::Document, nodes: &[RigNode]) -> (HumanoidBones, f32) {
        let mut hb = HumanoidBones::default();
        let mut facing_z = 1.0f32;

        if let Some(ext_root) = doc.as_json().extensions.as_ref() {
            if let Ok(serde_json::Value::Object(exts)) = serde_json::to_value(ext_root) {
                // VRM 1.0 (`VRMC_vrm`)：正面為 +Z
                if let Some(vrm1) = exts.get("VRMC_vrm") {
                    facing_z = 1.0;
                    if let Some(bones) = vrm1
                        .get("humanoid")
                        .and_then(|h| h.get("humanBones"))
                        .and_then(|b| b.as_object())
                    {
                        for (key, val) in bones {
                            if let Some(node_idx) = val.get("node").and_then(|n| n.as_u64()) {
                                Self::assign_humanoid_bone(&mut hb, key, node_idx as usize);
                            }
                        }
                        return (hb, facing_z);
                    }
                }
                // VRM 0.x (`VRM`)：正面為 -Z
                if let Some(vrm0) = exts.get("VRM") {
                    facing_z = -1.0;
                    if let Some(arr) = vrm0
                        .get("humanoid")
                        .and_then(|h| h.get("humanBones"))
                        .and_then(|b| b.as_array())
                    {
                        for item in arr {
                            if let (Some(key), Some(node_idx)) = (
                                item.get("bone").and_then(|b| b.as_str()),
                                item.get("node").and_then(|n| n.as_u64()),
                            ) {
                                Self::assign_humanoid_bone(&mut hb, key, node_idx as usize);
                            }
                        }
                        return (hb, facing_z);
                    }
                }
            }
        }

        // 一般 GLB（Mixamo / Blender / Unity）節點名稱啟發式比對
        let mut name_map = HashMap::new();
        for (idx, n) in nodes.iter().enumerate() {
            let norm = n
                .name
                .to_ascii_lowercase()
                .replace(['_', '-', ':', '.', ' '], "");
            if !norm.is_empty() {
                name_map.insert(norm, idx);
            }
        }
        let find = |patterns: &[&str]| -> Option<usize> {
            for pat in patterns {
                if let Some(&idx) = name_map.get(*pat) {
                    return Some(idx);
                }
            }
            for (k, &idx) in &name_map {
                if patterns.iter().any(|p| k.contains(p)) {
                    return Some(idx);
                }
            }
            None
        };

        hb.hips = find(&["hips", "pelvis", "mixamorig:hips", "j_bip_c_hips"]);
        hb.spine = find(&["spine", "mixamorigspine", "jbipcspine"]);
        hb.chest = find(&["chest", "upperchest", "spine2", "spine1", "jbipcupperchest"]);
        hb.neck = find(&["neck", "jbipcneck"]);
        hb.head = find(&["head", "jbipchead"]);
        hb.left_upper_arm = find(&["leftupperarm", "leftarm", "upperarml", "jbipclupperarm"]);
        hb.left_lower_arm = find(&["leftlowerarm", "leftforearm", "forearml", "jbipcllowerarm"]);
        hb.left_hand = find(&["lefthand", "handl", "jbipclhand"]);
        hb.right_upper_arm = find(&["rightupperarm", "rightarm", "upperarmr", "jbipcrupperarm"]);
        hb.right_lower_arm =
            find(&["rightlowerarm", "rightforearm", "forearmr", "jbipcrlowerarm"]);
        hb.right_hand = find(&["righthand", "handr", "jbipcrhand"]);
        hb.left_upper_leg = find(&["leftupperleg", "leftupleg", "thighl", "jbipclupperleg"]);
        hb.left_lower_leg = find(&["leftlowerleg", "leftleg", "shinl", "jbipcllowerleg"]);
        hb.right_upper_leg = find(&["rightupperleg", "rightupleg", "thighr", "jbipcrupperleg"]);
        hb.right_lower_leg = find(&["rightlowerleg", "rightleg", "shinr", "jbipcrlowerleg"]);

        (hb, facing_z)
    }

    /// 依 VRM 人形骨骼名稱填入 `HumanoidBones`
    fn assign_humanoid_bone(hb: &mut HumanoidBones, bone_name: &str, idx: usize) {
        match bone_name {
            "hips" => hb.hips = Some(idx),
            "spine" => hb.spine = Some(idx),
            "chest" | "upperChest" => hb.chest = Some(idx),
            "neck" => hb.neck = Some(idx),
            "head" => hb.head = Some(idx),
            "leftUpperArm" => hb.left_upper_arm = Some(idx),
            "leftLowerArm" => hb.left_lower_arm = Some(idx),
            "leftHand" => hb.left_hand = Some(idx),
            "rightUpperArm" => hb.right_upper_arm = Some(idx),
            "rightLowerArm" => hb.right_lower_arm = Some(idx),
            "rightHand" => hb.right_hand = Some(idx),
            "leftUpperLeg" => hb.left_upper_leg = Some(idx),
            "leftLowerLeg" => hb.left_lower_leg = Some(idx),
            "rightUpperLeg" => hb.right_upper_leg = Some(idx),
            "rightLowerLeg" => hb.right_lower_leg = Some(idx),
            _ => {}
        }
    }

    /// 將 `gltf::image::Data` 轉為 RGBA8 像素陣列
    fn convert_gltf_image_to_rgba(img: &gltf::image::Data) -> Vec<u8> {
        use gltf::image::Format;
        let px_count = (img.width * img.height) as usize;
        match img.format {
            Format::R8G8B8A8 => img.pixels.clone(),
            Format::R8G8B8 => {
                let mut out = Vec::with_capacity(px_count * 4);
                for c in img.pixels.chunks_exact(3) {
                    out.extend_from_slice(&[c[0], c[1], c[2], 255]);
                }
                out
            }
            Format::R8G8 => {
                let mut out = Vec::with_capacity(px_count * 4);
                for c in img.pixels.chunks_exact(2) {
                    out.extend_from_slice(&[c[0], c[0], c[0], c[1]]);
                }
                out
            }
            Format::R8 => {
                let mut out = Vec::with_capacity(px_count * 4);
                for &g in &img.pixels {
                    out.extend_from_slice(&[g, g, g, 255]);
                }
                out
            }
            _ => vec![255u8; px_count * 4],
        }
    }

    /// 建立標準 15 骨骼人形階層與靜止矩陣（供內建 3D 角色共用）
    fn build_standard_15_bone_rig() -> (
        Vec<RigNode>,
        Vec<usize>,
        Vec<Mat4>,
        Vec<Quat>,
        Vec<usize>,
        Vec<Mat4>,
    ) {
        let specs: &[(&str, Option<usize>, [f32; 3])] = &[
            ("hips", None, [0.0, 0.90, 0.0]),               // 0
            ("spine", Some(0), [0.0, 0.14, 0.0]),           // 1
            ("chest", Some(1), [0.0, 0.22, 0.0]),           // 2
            ("neck", Some(2), [0.0, 0.16, 0.0]),            // 3
            ("head", Some(3), [0.0, 0.10, 0.0]),            // 4
            ("leftUpperArm", Some(2), [-0.22, 0.12, 0.0]),  // 5
            ("leftLowerArm", Some(5), [0.0, -0.26, 0.0]),   // 6
            ("leftHand", Some(6), [0.0, -0.24, 0.0]),       // 7
            ("rightUpperArm", Some(2), [0.22, 0.12, 0.0]),  // 8
            ("rightLowerArm", Some(8), [0.0, -0.26, 0.0]),  // 9
            ("rightHand", Some(9), [0.0, -0.24, 0.0]),      // 10
            ("leftUpperLeg", Some(0), [-0.11, -0.06, 0.0]), // 11
            ("leftLowerLeg", Some(11), [0.0, -0.40, 0.0]),  // 12
            ("rightUpperLeg", Some(0), [0.11, -0.06, 0.0]), // 13
            ("rightLowerLeg", Some(13), [0.0, -0.40, 0.0]), // 14
        ];
        let nodes: Vec<RigNode> = specs
            .iter()
            .map(|(name, parent, pos)| RigNode {
                name: (*name).to_string(),
                parent: *parent,
                rest_translation: Vec3::from_array(*pos),
                rest_rotation: Quat::IDENTITY,
                rest_scale: Vec3::ONE,
            })
            .collect();
        let topo_order = Self::compute_topo_order(&nodes);
        let (rest_world_mats, rest_world_rots) =
            Self::compute_world_transforms(&nodes, &topo_order, &[]);
        let skin_joints: Vec<usize> = (0..nodes.len()).collect();
        let inverse_bind_matrices: Vec<Mat4> =
            rest_world_mats.iter().map(|m| m.inverse()).collect();
        (
            nodes,
            topo_order,
            rest_world_mats,
            rest_world_rots,
            skin_joints,
            inverse_bind_matrices,
        )
    }

    /// 將幾何頂點與索引上傳至 GPU 並封裝為 `GpuModel`
    #[allow(clippy::too_many_arguments)]
    fn finalize_builtin_gpu_model(
        name: &str,
        device: &wgpu::Device,
        mat_layout: &wgpu::BindGroupLayout,
        white_view: &wgpu::TextureView,
        sampler: &wgpu::Sampler,
        nodes: Vec<RigNode>,
        topo_order: Vec<usize>,
        rest_world_mats: Vec<Mat4>,
        rest_world_rots: Vec<Quat>,
        skin_joints: Vec<usize>,
        inverse_bind_matrices: Vec<Mat4>,
        verts: &[Vertex3D],
        indices: &[u32],
    ) -> GpuModel {
        let vertex_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("builtin_3d_vb"),
            contents: bytemuck::cast_slice(verts),
            usage: wgpu::BufferUsages::VERTEX,
        });

        // 自動將頭部骨骼 (joint=4) 與身體拆分為兩個圖元，支援「保留本人真實頭部」模式
        let mut body_indices = Vec::with_capacity(indices.len());
        let mut head_indices = Vec::new();
        for tri in indices.chunks_exact(3) {
            if verts[tri[0] as usize].joint_ids[0] == 4 {
                head_indices.extend_from_slice(tri);
            } else {
                body_indices.extend_from_slice(tri);
            }
        }

        let mut primitives = Vec::new();
        for (sub_indices, is_head) in [(body_indices, false), (head_indices, true)] {
            if sub_indices.is_empty() {
                continue;
            }
            let ib = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("builtin_3d_ib"),
                contents: bytemuck::cast_slice(&sub_indices),
                usage: wgpu::BufferUsages::INDEX,
            });
            let mat_bg = Self::create_material_bind_group(
                device,
                mat_layout,
                white_view,
                sampler,
                [1.0, 1.0, 1.0, 1.0],
                0.0,
                false,
            );
            primitives.push(GpuPrimitive {
                vertex_buffer: vertex_buffer.clone(),
                index_buffer: ib,
                index_count: sub_indices.len() as u32,
                material_bind_group: mat_bg,
                alpha_blend: false,
                double_sided: false,
                rigid_node: None,
                is_head,
            });
        }

        GpuModel {
            name: name.to_string(),
            nodes,
            topo_order,
            rest_world_mats,
            rest_world_rots,
            skin_joints,
            inverse_bind_matrices,
            humanoid: HumanoidBones {
                hips: Some(0),
                spine: Some(1),
                chest: Some(2),
                neck: Some(3),
                head: Some(4),
                left_upper_arm: Some(5),
                left_lower_arm: Some(6),
                left_hand: Some(7),
                right_upper_arm: Some(8),
                right_lower_arm: Some(9),
                right_hand: Some(10),
                left_upper_leg: Some(11),
                left_lower_leg: Some(12),
                right_upper_leg: Some(13),
                right_lower_leg: Some(14),
            },
            primitives,
            focus_y: 1.38,
            camera_dist: 1.48,
            facing_z: 1.0,
            body_scale: 1.65,
        }
    }

    /// 幾何輔助：於指定骨骼加入平滑 UV 橢球體（頭部、球形關節、反應爐核心）
    #[allow(clippy::too_many_arguments)]
    fn append_uv_sphere(
        verts: &mut Vec<Vertex3D>,
        indices: &mut Vec<u32>,
        rest_world_mats: &[Mat4],
        joint: usize,
        offset: Vec3,
        radii: Vec3,
        seg_u: usize,
        seg_v: usize,
        color: [f32; 4],
    ) {
        let world_c = rest_world_mats[joint].w_axis.truncate() + offset;
        let base = verts.len() as u32;
        for iv in 0..=seg_v {
            let v = iv as f32 / seg_v as f32;
            let phi = v * std::f32::consts::PI;
            let (sp, cp) = phi.sin_cos();
            for iu in 0..=seg_u {
                let u = iu as f32 / seg_u as f32;
                let theta = u * std::f32::consts::TAU;
                let (st, ct) = theta.sin_cos();
                let dir = Vec3::new(sp * ct, cp, sp * st);
                let pos = world_c + dir * radii;
                let norm = (dir / radii.max(Vec3::splat(1e-4))).normalize_or(Vec3::Y);
                verts.push(Vertex3D {
                    pos: pos.to_array(),
                    normal: norm.to_array(),
                    uv: [u, v],
                    color,
                    joint_ids: [joint as u32, 0, 0, 0],
                    weights: [1.0, 0.0, 0.0, 0.0],
                });
            }
        }
        let stride = (seg_u + 1) as u32;
        for iv in 0..seg_v as u32 {
            for iu in 0..seg_u as u32 {
                let a = base + iv * stride + iu;
                let b = a + stride;
                indices.extend_from_slice(&[a, b, a + 1, a + 1, b, b + 1]);
            }
        }
    }

    /// 幾何輔助：於指定骨骼兩端點間加入漸縮圓柱體（流線四肢、天線耳翼、背翼）
    #[allow(clippy::too_many_arguments)]
    fn append_tapered_cylinder(
        verts: &mut Vec<Vertex3D>,
        indices: &mut Vec<u32>,
        rest_world_mats: &[Mat4],
        joint: usize,
        p0_local: Vec3,
        p1_local: Vec3,
        r0: f32,
        r1: f32,
        segs: usize,
        color: [f32; 4],
    ) {
        let origin = rest_world_mats[joint].w_axis.truncate();
        let p0 = origin + p0_local;
        let p1 = origin + p1_local;
        let axis = (p1 - p0).normalize_or(Vec3::Y);
        let up_ref = if axis.y.abs() < 0.9 { Vec3::Y } else { Vec3::Z };
        let tangent = axis.cross(up_ref).normalize();
        let bitangent = axis.cross(tangent).normalize();

        let base = verts.len() as u32;
        for ring in [(p0, r0), (p1, r1)] {
            for i in 0..=segs {
                let ang = (i as f32 / segs as f32) * std::f32::consts::TAU;
                let (s, c) = ang.sin_cos();
                let n = (tangent * c + bitangent * s).normalize();
                let pos = ring.0 + n * ring.1;
                verts.push(Vertex3D {
                    pos: pos.to_array(),
                    normal: n.to_array(),
                    uv: [i as f32 / segs as f32, 0.0],
                    color,
                    joint_ids: [joint as u32, 0, 0, 0],
                    weights: [1.0, 0.0, 0.0, 0.0],
                });
            }
        }
        let stride = (segs + 1) as u32;
        for i in 0..segs as u32 {
            let a = base + i;
            let b = a + stride;
            indices.extend_from_slice(&[a, a + 1, b, a + 1, b + 1, b]);
        }
    }

    /// 建構內建高精細 3D 角色：✨ 高精細 3D 賽博守護者（曲面頭盔、天線耳翼、弧形護目鏡與發光雙眼、圓球關節與背翼）
    fn build_builtin_cyber_guardian_model(
        device: &wgpu::Device,
        mat_layout: &wgpu::BindGroupLayout,
        white_view: &wgpu::TextureView,
        sampler: &wgpu::Sampler,
    ) -> GpuModel {
        let (nodes, topo_order, rest_world_mats, rest_world_rots, skin_joints, inverse_bind_matrices) =
            Self::build_standard_15_bone_rig();

        let mut verts = Vec::new();
        let mut indices = Vec::new();

        let pearl_white = [0.92, 0.95, 0.99, 1.0];
        let slate_metal = [0.22, 0.26, 0.35, 1.0];
        let dark_frame = [0.10, 0.13, 0.19, 1.0];
        let cyan_glow = [0.24, 0.90, 1.00, 1.0];
        let gold_trim = [0.98, 0.78, 0.28, 1.0];
        let cobalt_armor = [0.18, 0.45, 0.88, 1.0];

        // 1. 骨盆與腰部裝甲（hips=0, spine=1）
        Self::append_uv_sphere(&mut verts, &mut indices, &rest_world_mats, 0, Vec3::ZERO, Vec3::new(0.135, 0.085, 0.105), 16, 10, slate_metal);
        Self::append_uv_sphere(&mut verts, &mut indices, &rest_world_mats, 0, Vec3::new(0.0, 0.03, 0.095), Vec3::new(0.045, 0.028, 0.022), 12, 8, gold_trim);
        Self::append_tapered_cylinder(&mut verts, &mut indices, &rest_world_mats, 1, Vec3::new(0.0, -0.02, 0.0), Vec3::new(0.0, 0.18, 0.0), 0.095, 0.122, 16, dark_frame);
        Self::append_uv_sphere(&mut verts, &mut indices, &rest_world_mats, 1, Vec3::new(0.0, 0.08, 0.01), Vec3::new(0.125, 0.095, 0.10), 16, 10, slate_metal);

        // 2. 胸甲、方舟反應爐核心、高領護頸與雙翼推進器（chest=2, neck=3）
        Self::append_uv_sphere(&mut verts, &mut indices, &rest_world_mats, 2, Vec3::new(0.0, 0.06, 0.01), Vec3::new(0.175, 0.135, 0.125), 20, 12, pearl_white);
        Self::append_uv_sphere(&mut verts, &mut indices, &rest_world_mats, 2, Vec3::new(0.0, 0.075, 0.115), Vec3::new(0.056, 0.056, 0.024), 16, 10, gold_trim);
        Self::append_uv_sphere(&mut verts, &mut indices, &rest_world_mats, 2, Vec3::new(0.0, 0.075, 0.128), Vec3::new(0.038, 0.038, 0.020), 16, 10, cyan_glow);
        // 雙肩斜向賽博能量背翼
        for side in [-1.0f32, 1.0] {
            Self::append_tapered_cylinder(&mut verts, &mut indices, &rest_world_mats, 2, Vec3::new(side * 0.08, 0.08, -0.09), Vec3::new(side * 0.30, 0.24, -0.20), 0.034, 0.010, 10, cobalt_armor);
            Self::append_tapered_cylinder(&mut verts, &mut indices, &rest_world_mats, 2, Vec3::new(side * 0.08, 0.04, -0.09), Vec3::new(side * 0.26, 0.14, -0.18), 0.022, 0.008, 10, cyan_glow);
        }
        Self::append_tapered_cylinder(&mut verts, &mut indices, &rest_world_mats, 3, Vec3::new(0.0, -0.02, 0.0), Vec3::new(0.0, 0.09, 0.0), 0.052, 0.046, 14, dark_frame);

        // 3. 曲面頭盔、面罩、發光雙眼與賽博貓耳天線（head=4）
        Self::append_uv_sphere(&mut verts, &mut indices, &rest_world_mats, 4, Vec3::new(0.0, 0.115, -0.005), Vec3::new(0.125, 0.132, 0.130), 22, 14, pearl_white);
        Self::append_uv_sphere(&mut verts, &mut indices, &rest_world_mats, 4, Vec3::new(0.0, 0.105, 0.055), Vec3::new(0.098, 0.082, 0.075), 18, 12, dark_frame);
        // 發光雙眼與額頭 V 形飾徽
        for side in [-1.0f32, 1.0] {
            Self::append_uv_sphere(&mut verts, &mut indices, &rest_world_mats, 4, Vec3::new(side * 0.042, 0.112, 0.118), Vec3::new(0.024, 0.015, 0.014), 12, 8, cyan_glow);
            // 耳機圓盤與向上延伸的賽博天線耳翼
            Self::append_uv_sphere(&mut verts, &mut indices, &rest_world_mats, 4, Vec3::new(side * 0.125, 0.115, 0.0), Vec3::new(0.022, 0.042, 0.042), 12, 8, gold_trim);
            Self::append_tapered_cylinder(&mut verts, &mut indices, &rest_world_mats, 4, Vec3::new(side * 0.085, 0.195, -0.01), Vec3::new(side * 0.145, 0.305, -0.03), 0.028, 0.006, 12, cobalt_armor);
            Self::append_tapered_cylinder(&mut verts, &mut indices, &rest_world_mats, 4, Vec3::new(side * 0.085, 0.195, 0.006), Vec3::new(side * 0.135, 0.285, -0.015), 0.012, 0.004, 10, cyan_glow);
        }
        Self::append_uv_sphere(&mut verts, &mut indices, &rest_world_mats, 4, Vec3::new(0.0, 0.185, 0.115), Vec3::new(0.020, 0.020, 0.016), 12, 8, gold_trim);

        // 4. 雙臂（球形肩關節、流線臂甲、前臂護腕與擬真手指）（left: 5,6,7 | right: 8,9,10）
        for (upper, lower, hand, side) in [(5usize, 6usize, 7usize, -1.0f32), (8, 9, 10, 1.0)] {
            // 肩甲與球形肩關節
            Self::append_uv_sphere(&mut verts, &mut indices, &rest_world_mats, upper, Vec3::new(0.0, 0.01, 0.0), Vec3::new(0.072, 0.068, 0.072), 16, 10, cobalt_armor);
            Self::append_uv_sphere(&mut verts, &mut indices, &rest_world_mats, upper, Vec3::new(side * 0.02, 0.035, 0.0), Vec3::new(0.062, 0.032, 0.058), 14, 8, gold_trim);
            Self::append_tapered_cylinder(&mut verts, &mut indices, &rest_world_mats, upper, Vec3::new(0.0, -0.03, 0.0), Vec3::new(0.0, -0.24, 0.0), 0.046, 0.038, 14, pearl_white);
            // 肘關節球與前臂護腕
            Self::append_uv_sphere(&mut verts, &mut indices, &rest_world_mats, lower, Vec3::ZERO, Vec3::new(0.040, 0.040, 0.040), 12, 8, slate_metal);
            Self::append_tapered_cylinder(&mut verts, &mut indices, &rest_world_mats, lower, Vec3::new(0.0, -0.02, 0.0), Vec3::new(0.0, -0.22, 0.0), 0.042, 0.034, 14, slate_metal);
            Self::append_tapered_cylinder(&mut verts, &mut indices, &rest_world_mats, lower, Vec3::new(side * 0.036, -0.05, 0.0), Vec3::new(side * 0.030, -0.19, 0.0), 0.011, 0.008, 8, cyan_glow);
            // 手掌與拇指／四指輪廓
            Self::append_uv_sphere(&mut verts, &mut indices, &rest_world_mats, hand, Vec3::new(0.0, -0.035, 0.0), Vec3::new(0.038, 0.048, 0.030), 12, 8, pearl_white);
            Self::append_tapered_cylinder(&mut verts, &mut indices, &rest_world_mats, hand, Vec3::new(-side * 0.025, -0.03, 0.015), Vec3::new(-side * 0.048, -0.068, 0.028), 0.012, 0.008, 8, gold_trim);
            Self::append_tapered_cylinder(&mut verts, &mut indices, &rest_world_mats, hand, Vec3::new(0.0, -0.07, 0.0), Vec3::new(0.0, -0.115, 0.008), 0.026, 0.016, 10, slate_metal);
        }

        // 5. 雙腿（髖關節球、流線大腿／小腿護甲與膝關節）（left: 11,12 | right: 13,14）
        for (thigh, shin) in [(11usize, 12usize), (13, 14)] {
            Self::append_uv_sphere(&mut verts, &mut indices, &rest_world_mats, thigh, Vec3::ZERO, Vec3::new(0.062, 0.062, 0.062), 14, 10, slate_metal);
            Self::append_tapered_cylinder(&mut verts, &mut indices, &rest_world_mats, thigh, Vec3::new(0.0, -0.04, 0.0), Vec3::new(0.0, -0.38, 0.0), 0.064, 0.048, 14, pearl_white);
            Self::append_uv_sphere(&mut verts, &mut indices, &rest_world_mats, shin, Vec3::ZERO, Vec3::new(0.052, 0.052, 0.056), 14, 10, gold_trim);
            Self::append_tapered_cylinder(&mut verts, &mut indices, &rest_world_mats, shin, Vec3::new(0.0, -0.04, 0.0), Vec3::new(0.0, -0.40, 0.0), 0.054, 0.040, 14, cobalt_armor);
        }

        Self::finalize_builtin_gpu_model(
            "高精細 3D 賽博守護者",
            device,
            mat_layout,
            white_view,
            sampler,
            nodes,
            topo_order,
            rest_world_mats,
            rest_world_rots,
            skin_joints,
            inverse_bind_matrices,
            &verts,
            &indices,
        )
    }

    /// 幾何輔助：於指定骨骼加入銳利稜角裝甲盒（鋼彈機甲與方塊機甲共用）
    #[allow(clippy::too_many_arguments)]
    fn append_armor_box(
        verts: &mut Vec<Vertex3D>,
        indices: &mut Vec<u32>,
        rest_world_mats: &[Mat4],
        joint: usize,
        center: Vec3,
        half: Vec3,
        color: [f32; 4],
    ) {
        let world_c = rest_world_mats[joint].w_axis.truncate() + center;
        let base = verts.len() as u32;
        let faces: &[([f32; 3], [[f32; 3]; 4])] = &[
            ([0.0, 0.0, 1.0], [[-1.0, -1.0, 1.0], [1.0, -1.0, 1.0], [1.0, 1.0, 1.0], [-1.0, 1.0, 1.0]]),
            ([0.0, 0.0, -1.0], [[1.0, -1.0, -1.0], [-1.0, -1.0, -1.0], [-1.0, 1.0, -1.0], [1.0, 1.0, -1.0]]),
            ([1.0, 0.0, 0.0], [[1.0, -1.0, 1.0], [1.0, -1.0, -1.0], [1.0, 1.0, -1.0], [1.0, 1.0, 1.0]]),
            ([-1.0, 0.0, 0.0], [[-1.0, -1.0, -1.0], [-1.0, -1.0, 1.0], [-1.0, 1.0, 1.0], [-1.0, 1.0, -1.0]]),
            ([0.0, 1.0, 0.0], [[-1.0, 1.0, 1.0], [1.0, 1.0, 1.0], [1.0, 1.0, -1.0], [-1.0, 1.0, -1.0]]),
            ([0.0, -1.0, 0.0], [[-1.0, -1.0, -1.0], [1.0, -1.0, -1.0], [1.0, -1.0, 1.0], [-1.0, -1.0, 1.0]]),
        ];
        for (fi, (n, corners)) in faces.iter().enumerate() {
            let v0 = base + (fi * 4) as u32;
            for c in corners {
                let p = world_c + Vec3::new(c[0] * half.x, c[1] * half.y, c[2] * half.z);
                verts.push(Vertex3D {
                    pos: p.to_array(),
                    normal: *n,
                    uv: [0.0, 0.0],
                    color,
                    joint_ids: [joint as u32, 0, 0, 0],
                    weights: [1.0, 0.0, 0.0, 0.0],
                });
            }
            indices.extend_from_slice(&[v0, v0 + 1, v0 + 2, v0, v0 + 2, v0 + 3]);
        }
    }

    /// 建構內建鋼彈風格高精細 3D 機甲：🛡️ 高精細 3D 蒼穹鋼彈機甲（經典紅白藍金配色、V 字天線、胸口散熱孔與雙光束軍刀翼）
    fn build_builtin_gundam_model(
        device: &wgpu::Device,
        mat_layout: &wgpu::BindGroupLayout,
        white_view: &wgpu::TextureView,
        sampler: &wgpu::Sampler,
    ) -> GpuModel {
        let (nodes, topo_order, rest_world_mats, rest_world_rots, skin_joints, inverse_bind_matrices) =
            Self::build_standard_15_bone_rig();

        let mut verts = Vec::new();
        let mut indices = Vec::new();

        let g_white = [0.94, 0.96, 0.99, 1.0];
        let g_blue = [0.11, 0.30, 0.76, 1.0];
        let g_red = [0.84, 0.16, 0.20, 1.0];
        let g_yellow = [0.99, 0.80, 0.18, 1.0];
        let g_frame = [0.18, 0.21, 0.27, 1.0];
        let g_eye = [0.22, 0.96, 0.92, 1.0];

        // 1. 裙甲與紅色核心腰腹（hips=0, spine=1）
        Self::append_armor_box(&mut verts, &mut indices, &rest_world_mats, 0, Vec3::new(0.0, 0.0, 0.0), Vec3::new(0.145, 0.07, 0.095), g_white);
        Self::append_armor_box(&mut verts, &mut indices, &rest_world_mats, 0, Vec3::new(0.0, 0.01, 0.098), Vec3::new(0.036, 0.055, 0.018), g_red);
        Self::append_armor_box(&mut verts, &mut indices, &rest_world_mats, 0, Vec3::new(0.0, 0.03, 0.112), Vec3::new(0.022, 0.022, 0.010), g_yellow);
        Self::append_armor_box(&mut verts, &mut indices, &rest_world_mats, 1, Vec3::new(0.0, 0.075, 0.0), Vec3::new(0.125, 0.095, 0.088), g_red);
        Self::append_armor_box(&mut verts, &mut indices, &rest_world_mats, 1, Vec3::new(0.0, 0.08, 0.092), Vec3::new(0.055, 0.06, 0.015), g_frame);

        // 2. 鋼彈皇家藍胸甲、雙黃散熱進氣口、紅色駕駛艙蓋與雙翼＋光束軍刀背包（chest=2, neck=3）
        Self::append_armor_box(&mut verts, &mut indices, &rest_world_mats, 2, Vec3::new(0.0, 0.06, 0.0), Vec3::new(0.185, 0.125, 0.115), g_blue);
        Self::append_armor_box(&mut verts, &mut indices, &rest_world_mats, 2, Vec3::new(0.0, 0.05, 0.118), Vec3::new(0.042, 0.075, 0.024), g_red);
        // 雙側黃色進氣散熱口與白色高領護頸
        for side in [-1.0f32, 1.0] {
            Self::append_armor_box(&mut verts, &mut indices, &rest_world_mats, 2, Vec3::new(side * 0.105, 0.065, 0.112), Vec3::new(0.042, 0.032, 0.018), g_yellow);
            Self::append_armor_box(&mut verts, &mut indices, &rest_world_mats, 2, Vec3::new(side * 0.075, 0.165, 0.02), Vec3::new(0.026, 0.035, 0.068), g_white);
            // 背後噴射背包、光束軍刀柄與藍白自由雙翼
            Self::append_tapered_cylinder(&mut verts, &mut indices, &rest_world_mats, 2, Vec3::new(side * 0.09, 0.12, -0.11), Vec3::new(side * 0.16, 0.27, -0.17), 0.014, 0.011, 10, g_white);
            Self::append_tapered_cylinder(&mut verts, &mut indices, &rest_world_mats, 2, Vec3::new(side * 0.07, 0.09, -0.12), Vec3::new(side * 0.34, 0.26, -0.22), 0.040, 0.012, 8, g_blue);
            Self::append_tapered_cylinder(&mut verts, &mut indices, &rest_world_mats, 2, Vec3::new(side * 0.07, 0.04, -0.12), Vec3::new(side * 0.30, 0.14, -0.20), 0.028, 0.008, 8, g_white);
        }
        Self::append_armor_box(&mut verts, &mut indices, &rest_world_mats, 2, Vec3::new(0.0, 0.06, -0.12), Vec3::new(0.11, 0.10, 0.045), g_frame);
        Self::append_tapered_cylinder(&mut verts, &mut indices, &rest_world_mats, 3, Vec3::new(0.0, -0.02, 0.0), Vec3::new(0.0, 0.09, 0.0), 0.050, 0.044, 12, g_frame);

        // 3. 鋼彈頭部（白色頭盔、紅色頭頂感應器、金色 V 字天線與發光雙眼）（head=4）
        Self::append_armor_box(&mut verts, &mut indices, &rest_world_mats, 4, Vec3::new(0.0, 0.11, 0.0), Vec3::new(0.112, 0.115, 0.115), g_white);
        Self::append_armor_box(&mut verts, &mut indices, &rest_world_mats, 4, Vec3::new(0.0, 0.235, 0.0), Vec3::new(0.028, 0.030, 0.105), g_white);
        Self::append_armor_box(&mut verts, &mut indices, &rest_world_mats, 4, Vec3::new(0.0, 0.235, 0.108), Vec3::new(0.022, 0.022, 0.015), g_red);
        // 面罩、發光雙眼與紅色下巴
        Self::append_armor_box(&mut verts, &mut indices, &rest_world_mats, 4, Vec3::new(0.0, 0.10, 0.112), Vec3::new(0.078, 0.032, 0.012), g_frame);
        Self::append_armor_box(&mut verts, &mut indices, &rest_world_mats, 4, Vec3::new(0.0, 0.045, 0.114), Vec3::new(0.062, 0.032, 0.014), g_white);
        Self::append_armor_box(&mut verts, &mut indices, &rest_world_mats, 4, Vec3::new(0.0, 0.015, 0.116), Vec3::new(0.026, 0.018, 0.014), g_red);
        for side in [-1.0f32, 1.0] {
            Self::append_armor_box(&mut verts, &mut indices, &rest_world_mats, 4, Vec3::new(side * 0.036, 0.105, 0.122), Vec3::new(0.022, 0.012, 0.008), g_eye);
            // 金色 V 字天線刃片
            Self::append_tapered_cylinder(&mut verts, &mut indices, &rest_world_mats, 4, Vec3::new(side * 0.015, 0.17, 0.125), Vec3::new(side * 0.165, 0.295, 0.105), 0.015, 0.004, 8, g_yellow);
            // 雙側耳部排氣護片
            Self::append_armor_box(&mut verts, &mut indices, &rest_world_mats, 4, Vec3::new(side * 0.122, 0.095, 0.0), Vec3::new(0.016, 0.048, 0.048), g_frame);
        }
        Self::append_armor_box(&mut verts, &mut indices, &rest_world_mats, 4, Vec3::new(0.0, 0.172, 0.128), Vec3::new(0.022, 0.022, 0.014), g_red);

        // 4. 多層立體鋼彈肩甲、手臂裝甲與機械手（left: 5,6,7 | right: 8,9,10）
        for (upper, lower, hand, side) in [(5usize, 6usize, 7usize, -1.0f32), (8, 9, 10, 1.0)] {
            Self::append_armor_box(&mut verts, &mut indices, &rest_world_mats, upper, Vec3::new(side * 0.015, 0.02, 0.0), Vec3::new(0.088, 0.068, 0.082), g_white);
            Self::append_armor_box(&mut verts, &mut indices, &rest_world_mats, upper, Vec3::new(side * 0.03, 0.075, 0.0), Vec3::new(0.065, 0.020, 0.068), g_blue);
            Self::append_armor_box(&mut verts, &mut indices, &rest_world_mats, upper, Vec3::new(side * 0.092, 0.015, 0.0), Vec3::new(0.016, 0.042, 0.055), g_red);
            Self::append_armor_box(&mut verts, &mut indices, &rest_world_mats, upper, Vec3::new(0.0, -0.13, 0.0), Vec3::new(0.046, 0.11, 0.046), g_white);

            Self::append_uv_sphere(&mut verts, &mut indices, &rest_world_mats, lower, Vec3::ZERO, Vec3::new(0.040, 0.040, 0.040), 10, 8, g_frame);
            Self::append_armor_box(&mut verts, &mut indices, &rest_world_mats, lower, Vec3::new(0.0, -0.115, 0.0), Vec3::new(0.048, 0.115, 0.050), g_white);
            Self::append_armor_box(&mut verts, &mut indices, &rest_world_mats, lower, Vec3::new(side * 0.048, -0.11, 0.0), Vec3::new(0.014, 0.085, 0.042), g_blue);

            Self::append_armor_box(&mut verts, &mut indices, &rest_world_mats, hand, Vec3::new(0.0, -0.045, 0.0), Vec3::new(0.038, 0.048, 0.032), g_frame);
        }

        // 5. 雙腿裝甲（left: 11,12 | right: 13,14）
        for (thigh, shin) in [(11usize, 12usize), (13, 14)] {
            Self::append_armor_box(&mut verts, &mut indices, &rest_world_mats, thigh, Vec3::new(0.0, -0.19, 0.0), Vec3::new(0.064, 0.185, 0.064), g_white);
            Self::append_armor_box(&mut verts, &mut indices, &rest_world_mats, shin, Vec3::ZERO, Vec3::new(0.055, 0.050, 0.058), g_blue);
            Self::append_armor_box(&mut verts, &mut indices, &rest_world_mats, shin, Vec3::new(0.0, -0.20, 0.0), Vec3::new(0.058, 0.195, 0.060), g_white);
        }

        Self::finalize_builtin_gpu_model(
            "高精細 3D 蒼穹鋼彈機甲",
            device,
            mat_layout,
            white_view,
            sampler,
            nodes,
            topo_order,
            rest_world_mats,
            rest_world_rots,
            skin_joints,
            inverse_bind_matrices,
            &verts,
            &indices,
        )
    }

    /// 建構內建高精細 3D 角色：👊 北斗神拳·拳四郎（刺蝟短髮、濃眉、胸口北斗七星傷痕、敞開藍背心、左肩三尖刺護肩與露指戰術拳套）
    fn build_builtin_kenshiro_model(
        device: &wgpu::Device,
        mat_layout: &wgpu::BindGroupLayout,
        white_view: &wgpu::TextureView,
        sampler: &wgpu::Sampler,
    ) -> GpuModel {
        let (nodes, topo_order, rest_world_mats, rest_world_rots, skin_joints, inverse_bind_matrices) =
            Self::build_standard_15_bone_rig();

        let mut verts = Vec::new();
        let mut indices = Vec::new();

        let skin_tan = [0.85, 0.65, 0.51, 1.0];
        let hair_dark = [0.11, 0.11, 0.14, 1.0];
        let vest_blue = [0.15, 0.25, 0.45, 1.0];
        let leather_brown = [0.30, 0.18, 0.12, 1.0];
        let glove_dark = [0.16, 0.14, 0.17, 1.0];
        let scar_red = [0.64, 0.16, 0.19, 1.0];
        let silver_stud = [0.80, 0.84, 0.90, 1.0];
        let brass_gold = [0.90, 0.72, 0.24, 1.0];
        let denim_navy = [0.14, 0.18, 0.28, 1.0];
        let eye_white = [0.95, 0.96, 0.98, 1.0];

        // 1. 骨盆皮革寬腰帶、黃銅扣與健碩腹肌（hips=0, spine=1）
        Self::append_uv_sphere(&mut verts, &mut indices, &rest_world_mats, 0, Vec3::ZERO, Vec3::new(0.140, 0.085, 0.105), 16, 10, denim_navy);
        Self::append_armor_box(&mut verts, &mut indices, &rest_world_mats, 0, Vec3::new(0.0, 0.045, 0.0), Vec3::new(0.145, 0.032, 0.108), leather_brown);
        Self::append_armor_box(&mut verts, &mut indices, &rest_world_mats, 0, Vec3::new(0.0, 0.045, 0.112), Vec3::new(0.042, 0.036, 0.012), brass_gold);
        // 腹肌塊狀刻畫
        Self::append_tapered_cylinder(&mut verts, &mut indices, &rest_world_mats, 1, Vec3::new(0.0, -0.02, 0.0), Vec3::new(0.0, 0.18, 0.0), 0.115, 0.140, 16, skin_tan);
        for row in [0.02f32, 0.08, 0.14] {
            for side in [-1.0f32, 1.0] {
                Self::append_uv_sphere(&mut verts, &mut indices, &rest_world_mats, 1, Vec3::new(side * 0.038, row, 0.095), Vec3::new(0.034, 0.024, 0.022), 10, 8, skin_tan);
            }
        }

        // 2. 壯碩胸膛、北斗七星七道傷痕與敞開式無袖藍皮背心（chest=2, neck=3）
        Self::append_uv_sphere(&mut verts, &mut indices, &rest_world_mats, 2, Vec3::new(0.0, 0.06, 0.005), Vec3::new(0.182, 0.135, 0.122), 20, 12, skin_tan);
        // 北斗七星傷痕（4 顆勺身 + 3 顆勺柄）
        let scars: &[(f32, f32, f32)] = &[
            (-0.055, 0.105, 0.120),
            (-0.010, 0.100, 0.126),
            (-0.052, 0.060, 0.124),
            (-0.008, 0.058, 0.128),
            (0.035, 0.035, 0.125),
            (0.065, 0.005, 0.118),
            (0.082, -0.030, 0.110),
        ];
        for &(sx, sy, sz) in scars {
            Self::append_uv_sphere(&mut verts, &mut indices, &rest_world_mats, 2, Vec3::new(sx, sy, sz), Vec3::new(0.012, 0.012, 0.009), 8, 6, scar_red);
        }
        // 敞開無袖藍背心（左右前片、背部、翻領與銀色鉚釘）
        Self::append_armor_box(&mut verts, &mut indices, &rest_world_mats, 2, Vec3::new(0.0, 0.055, -0.045), Vec3::new(0.186, 0.132, 0.075), vest_blue);
        for side in [-1.0f32, 1.0] {
            Self::append_armor_box(&mut verts, &mut indices, &rest_world_mats, 2, Vec3::new(side * 0.135, 0.055, 0.035), Vec3::new(0.058, 0.128, 0.095), vest_blue);
            // 立領與翻領
            Self::append_armor_box(&mut verts, &mut indices, &rest_world_mats, 2, Vec3::new(side * 0.095, 0.155, 0.045), Vec3::new(0.032, 0.042, 0.078), vest_blue);
            Self::append_uv_sphere(&mut verts, &mut indices, &rest_world_mats, 2, Vec3::new(side * 0.115, 0.125, 0.120), Vec3::new(0.011, 0.011, 0.011), 8, 6, silver_stud);
            Self::append_uv_sphere(&mut verts, &mut indices, &rest_world_mats, 2, Vec3::new(side * 0.115, 0.065, 0.126), Vec3::new(0.011, 0.011, 0.011), 8, 6, silver_stud);
        }
        // 粗壯頸部與斜方肌
        Self::append_tapered_cylinder(&mut verts, &mut indices, &rest_world_mats, 3, Vec3::new(0.0, -0.02, 0.0), Vec3::new(0.0, 0.09, 0.0), 0.062, 0.054, 14, skin_tan);

        // 3. 拳四郎頭部：剛毅臉龐、濃眉銳眼與刺蝟短髮（head=4，自動拆出支援保留真人頭部模式）
        Self::append_uv_sphere(&mut verts, &mut indices, &rest_world_mats, 4, Vec3::new(0.0, 0.105, 0.005), Vec3::new(0.105, 0.122, 0.112), 20, 14, skin_tan);
        // 剛毅下顎與鼻子
        Self::append_armor_box(&mut verts, &mut indices, &rest_world_mats, 4, Vec3::new(0.0, 0.038, 0.035), Vec3::new(0.065, 0.038, 0.075), skin_tan);
        Self::append_tapered_cylinder(&mut verts, &mut indices, &rest_world_mats, 4, Vec3::new(0.0, 0.105, 0.105), Vec3::new(0.0, 0.072, 0.124), 0.010, 0.014, 8, skin_tan);
        // 濃眉與銳利雙眼
        for side in [-1.0f32, 1.0] {
            Self::append_uv_sphere(&mut verts, &mut indices, &rest_world_mats, 4, Vec3::new(side * 0.038, 0.108, 0.108), Vec3::new(0.018, 0.009, 0.008), 10, 6, eye_white);
            Self::append_uv_sphere(&mut verts, &mut indices, &rest_world_mats, 4, Vec3::new(side * 0.038, 0.108, 0.115), Vec3::new(0.009, 0.008, 0.006), 8, 6, hair_dark);
            Self::append_tapered_cylinder(&mut verts, &mut indices, &rest_world_mats, 4, Vec3::new(side * 0.016, 0.125, 0.114), Vec3::new(side * 0.062, 0.138, 0.102), 0.009, 0.007, 8, hair_dark);
        }
        // 濃密刺蝟短髮（頭頂與後腦髮束）
        Self::append_uv_sphere(&mut verts, &mut indices, &rest_world_mats, 4, Vec3::new(0.0, 0.145, -0.018), Vec3::new(0.115, 0.095, 0.118), 18, 12, hair_dark);
        for (sx, sy, sz, tx, ty, tz) in [
            (0.0, 0.21, 0.02, 0.0, 0.29, -0.01),
            (-0.055, 0.19, 0.02, -0.105, 0.26, -0.02),
            (0.055, 0.19, 0.02, 0.105, 0.26, -0.02),
            (-0.085, 0.15, -0.01, -0.135, 0.19, -0.05),
            (0.085, 0.15, -0.01, 0.135, 0.19, -0.05),
            (-0.04, 0.17, 0.06, -0.06, 0.23, 0.08),
            (0.04, 0.17, 0.06, 0.06, 0.23, 0.08),
        ] {
            Self::append_tapered_cylinder(&mut verts, &mut indices, &rest_world_mats, 4, Vec3::new(sx, sy, sz), Vec3::new(tx, ty, tz), 0.036, 0.006, 10, hair_dark);
        }

        // 4. 雙臂（左肩標誌性三尖刺鋼藍護肩、右肩肌肉裸露、雙腕皮革護腕與露指拳套）
        for (upper, lower, hand, side, has_pauldron) in
            [(5usize, 6usize, 7usize, -1.0f32, true), (8, 9, 10, 1.0, false)]
        {
            if has_pauldron {
                // 左肩藍黑皮革護肩＋三根銀色金屬尖刺
                Self::append_uv_sphere(&mut verts, &mut indices, &rest_world_mats, upper, Vec3::new(-0.01, 0.02, 0.0), Vec3::new(0.086, 0.072, 0.086), 16, 10, vest_blue);
                for (dx, dy, dz) in [(-0.04, 0.13, 0.02), (-0.09, 0.09, 0.0), (-0.04, 0.11, -0.04)] {
                    Self::append_tapered_cylinder(&mut verts, &mut indices, &rest_world_mats, upper, Vec3::new(-0.01, 0.04, 0.0), Vec3::new(dx, dy, dz), 0.022, 0.004, 10, silver_stud);
                }
            } else {
                // 右肩健碩三角肌
                Self::append_uv_sphere(&mut verts, &mut indices, &rest_world_mats, upper, Vec3::ZERO, Vec3::new(0.068, 0.066, 0.068), 14, 10, skin_tan);
            }
            // 上臂二頭肌
            Self::append_tapered_cylinder(&mut verts, &mut indices, &rest_world_mats, upper, Vec3::new(0.0, -0.03, 0.0), Vec3::new(0.0, -0.24, 0.0), 0.056, 0.046, 14, skin_tan);
            // 肘部與前臂＋深褐鉚釘護腕
            Self::append_uv_sphere(&mut verts, &mut indices, &rest_world_mats, lower, Vec3::ZERO, Vec3::new(0.046, 0.046, 0.046), 12, 8, skin_tan);
            Self::append_tapered_cylinder(&mut verts, &mut indices, &rest_world_mats, lower, Vec3::new(0.0, -0.02, 0.0), Vec3::new(0.0, -0.12, 0.0), 0.048, 0.044, 14, skin_tan);
            Self::append_tapered_cylinder(&mut verts, &mut indices, &rest_world_mats, lower, Vec3::new(0.0, -0.11, 0.0), Vec3::new(0.0, -0.23, 0.0), 0.048, 0.040, 14, leather_brown);
            Self::append_uv_sphere(&mut verts, &mut indices, &rest_world_mats, lower, Vec3::new(side * 0.042, -0.17, 0.0), Vec3::new(0.010, 0.010, 0.010), 8, 6, silver_stud);
            // 露指格鬥拳套
            Self::append_uv_sphere(&mut verts, &mut indices, &rest_world_mats, hand, Vec3::new(0.0, -0.035, 0.0), Vec3::new(0.042, 0.046, 0.036), 12, 8, glove_dark);
            Self::append_tapered_cylinder(&mut verts, &mut indices, &rest_world_mats, hand, Vec3::new(0.0, -0.065, 0.0), Vec3::new(0.0, -0.105, 0.008), 0.028, 0.020, 10, skin_tan);
        }

        // 5. 雙腿深藍長褲與皮革長靴（left: 11,12 | right: 13,14）
        for (thigh, shin) in [(11usize, 12usize), (13, 14)] {
            Self::append_tapered_cylinder(&mut verts, &mut indices, &rest_world_mats, thigh, Vec3::new(0.0, -0.03, 0.0), Vec3::new(0.0, -0.39, 0.0), 0.072, 0.056, 14, denim_navy);
            Self::append_tapered_cylinder(&mut verts, &mut indices, &rest_world_mats, shin, Vec3::new(0.0, -0.01, 0.0), Vec3::new(0.0, -0.20, 0.0), 0.056, 0.050, 14, denim_navy);
            Self::append_tapered_cylinder(&mut verts, &mut indices, &rest_world_mats, shin, Vec3::new(0.0, -0.20, 0.0), Vec3::new(0.0, -0.41, 0.0), 0.054, 0.046, 14, leather_brown);
        }

        Self::finalize_builtin_gpu_model(
            "高精細 3D 北斗神拳·拳四郎",
            device,
            mat_layout,
            white_view,
            sampler,
            nodes,
            topo_order,
            rest_world_mats,
            rest_world_rots,
            skin_joints,
            inverse_bind_matrices,
            &verts,
            &indices,
        )
    }

    /// 建構內建 15 骨骼經典 3D 方塊機甲人偶（支援完整手臂、肩膀、胸腹與頭部追蹤）
    fn build_builtin_mecha_model(
        device: &wgpu::Device,
        mat_layout: &wgpu::BindGroupLayout,
        white_view: &wgpu::TextureView,
        sampler: &wgpu::Sampler,
    ) -> GpuModel {
        let (nodes, topo_order, rest_world_mats, rest_world_rots, skin_joints, inverse_bind_matrices) =
            Self::build_standard_15_bone_rig();

        let mut verts = Vec::new();
        let mut indices = Vec::new();

        // 輔助函式：在指定骨骼靜止空間加入著色 3D 方塊
        let mut add_box = |joint: usize, center: Vec3, half: Vec3, color: [f32; 4]| {
            let world_c = rest_world_mats[joint].w_axis.truncate() + center;
            let base = verts.len() as u32;
            let faces: &[([f32; 3], [[f32; 3]; 4])] = &[
                ([0.0, 0.0, 1.0], [[-1.0, -1.0, 1.0], [1.0, -1.0, 1.0], [1.0, 1.0, 1.0], [-1.0, 1.0, 1.0]]),
                ([0.0, 0.0, -1.0], [[1.0, -1.0, -1.0], [-1.0, -1.0, -1.0], [-1.0, 1.0, -1.0], [1.0, 1.0, -1.0]]),
                ([1.0, 0.0, 0.0], [[1.0, -1.0, 1.0], [1.0, -1.0, -1.0], [1.0, 1.0, -1.0], [1.0, 1.0, 1.0]]),
                ([-1.0, 0.0, 0.0], [[-1.0, -1.0, -1.0], [-1.0, -1.0, 1.0], [-1.0, 1.0, 1.0], [-1.0, 1.0, -1.0]]),
                ([0.0, 1.0, 0.0], [[-1.0, 1.0, 1.0], [1.0, 1.0, 1.0], [1.0, 1.0, -1.0], [-1.0, 1.0, -1.0]]),
                ([0.0, -1.0, 0.0], [[-1.0, -1.0, -1.0], [1.0, -1.0, -1.0], [1.0, -1.0, 1.0], [-1.0, -1.0, 1.0]]),
            ];
            for (fi, (n, corners)) in faces.iter().enumerate() {
                let v0 = base + (fi * 4) as u32;
                for c in corners {
                    let p = world_c + Vec3::new(c[0] * half.x, c[1] * half.y, c[2] * half.z);
                    verts.push(Vertex3D {
                        pos: p.to_array(),
                        normal: *n,
                        uv: [0.0, 0.0],
                        color,
                        joint_ids: [joint as u32, 0, 0, 0],
                        weights: [1.0, 0.0, 0.0, 0.0],
                    });
                }
                indices.extend_from_slice(&[v0, v0 + 1, v0 + 2, v0, v0 + 2, v0 + 3]);
            }
        };

        let armor_light = [0.88, 0.91, 0.96, 1.0];
        let armor_dark = [0.18, 0.22, 0.30, 1.0];
        let accent_cyan = [0.22, 0.85, 0.98, 1.0];
        let accent_gold = [0.98, 0.78, 0.25, 1.0];

        // 骨盆與軀幹
        add_box(0, Vec3::new(0.0, 0.0, 0.0), Vec3::new(0.13, 0.08, 0.09), armor_dark);
        add_box(1, Vec3::new(0.0, 0.08, 0.0), Vec3::new(0.12, 0.11, 0.085), armor_dark);
        add_box(2, Vec3::new(0.0, 0.06, 0.0), Vec3::new(0.17, 0.13, 0.105), armor_light);
        add_box(2, Vec3::new(0.0, 0.07, 0.105), Vec3::new(0.055, 0.055, 0.018), accent_cyan);
        // 頸部與頭部＋發光護目鏡
        add_box(3, Vec3::new(0.0, 0.03, 0.0), Vec3::new(0.05, 0.05, 0.05), armor_dark);
        add_box(4, Vec3::new(0.0, 0.11, 0.0), Vec3::new(0.115, 0.12, 0.115), armor_light);
        add_box(4, Vec3::new(0.0, 0.12, 0.115), Vec3::new(0.09, 0.036, 0.018), accent_cyan);
        add_box(4, Vec3::new(-0.125, 0.12, 0.0), Vec3::new(0.018, 0.05, 0.045), accent_gold);
        add_box(4, Vec3::new(0.125, 0.12, 0.0), Vec3::new(0.018, 0.05, 0.045), accent_gold);
        // 左臂
        add_box(5, Vec3::new(0.0, 0.02, 0.0), Vec3::new(0.07, 0.055, 0.07), accent_cyan);
        add_box(5, Vec3::new(0.0, -0.12, 0.0), Vec3::new(0.048, 0.12, 0.048), armor_light);
        add_box(6, Vec3::new(0.0, -0.12, 0.0), Vec3::new(0.042, 0.115, 0.042), armor_dark);
        add_box(7, Vec3::new(0.0, -0.05, 0.0), Vec3::new(0.045, 0.055, 0.038), accent_gold);
        // 右臂
        add_box(8, Vec3::new(0.0, 0.02, 0.0), Vec3::new(0.07, 0.055, 0.07), accent_cyan);
        add_box(8, Vec3::new(0.0, -0.12, 0.0), Vec3::new(0.048, 0.12, 0.048), armor_light);
        add_box(9, Vec3::new(0.0, -0.12, 0.0), Vec3::new(0.042, 0.115, 0.042), armor_dark);
        add_box(10, Vec3::new(0.0, -0.05, 0.0), Vec3::new(0.045, 0.055, 0.038), accent_gold);
        // 雙腿
        add_box(11, Vec3::new(0.0, -0.19, 0.0), Vec3::new(0.06, 0.19, 0.06), armor_light);
        add_box(12, Vec3::new(0.0, -0.20, 0.0), Vec3::new(0.052, 0.20, 0.052), armor_dark);
        add_box(13, Vec3::new(0.0, -0.19, 0.0), Vec3::new(0.06, 0.19, 0.06), armor_light);
        add_box(14, Vec3::new(0.0, -0.20, 0.0), Vec3::new(0.052, 0.20, 0.052), armor_dark);

        Self::finalize_builtin_gpu_model(
            "經典 3D 方塊機甲",
            device,
            mat_layout,
            white_view,
            sampler,
            nodes,
            topo_order,
            rest_world_mats,
            rest_world_rots,
            skin_joints,
            inverse_bind_matrices,
            &verts,
            &indices,
        )
    }
}

/// 將 3D 渲染出的 RGBA8 透明前景影像合成到背景緩衝上
pub fn composite_3d_rgba_over_frame(dst_rgba: &mut [u8], src_3d_rgba: &[u8]) {
    for (dst, src) in dst_rgba
        .chunks_exact_mut(4)
        .zip(src_3d_rgba.chunks_exact(4))
    {
        let a = src[3] as u32;
        if a == 0 {
            continue;
        }
        if a >= 254 {
            dst.copy_from_slice(src);
        } else {
            let inv = 255 - a;
            dst[0] = ((src[0] as u32 * a + dst[0] as u32 * inv) / 255) as u8;
            dst[1] = ((src[1] as u32 * a + dst[1] as u32 * inv) / 255) as u8;
            dst[2] = ((src[2] as u32 * a + dst[2] as u32 * inv) / 255) as u8;
            dst[3] = 255;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 驗證 wgpu 離線 3D 骨骼蒙皮渲染能成功初始化並產出非空白 RGBA8 影格
    #[test]
    fn test_avatar_3d_offscreen_render() {
        let mut renderer = Avatar3DRenderer::new().expect("wgpu offscreen renderer init failed");
        let pose = AvatarPoseInput {
            head_px: Some((320.0, 140.0)),
            shoulder_center_px: Some((320.0, 210.0)),
            shoulder_left_px: Some((260.0, 215.0)),
            shoulder_right_px: Some((380.0, 215.0)),
            elbow_left_px: Some((210.0, 270.0)),
            elbow_right_px: Some((430.0, 260.0)),
            hand_left_px: Some((180.0, 200.0)),
            hand_right_px: Some((450.0, 170.0)),
            hip_center_px: Some((320.0, 360.0)),
            shoulder_width_px: 120.0,
        };
        let rgba = renderer
            .render_rgba(&pose, Some("✌️ 剪刀手"), false, 1.0, 0.0, 0.5)
            .expect("render_rgba returned None");
        assert_eq!(rgba.len(), VCAM_WIDTH * VCAM_HEIGHT * 4);
        let non_transparent_pixels = rgba.chunks_exact(4).filter(|p| p[3] > 0).count();
        assert!(
            non_transparent_pixels > 500,
            "3D 角色渲染應產生可見像素，實際={}",
            non_transparent_pixels
        );

        renderer.load_builtin_model(Builtin3DModelKind::GundamStyle);
        let gundam_headless = renderer
            .render_rgba(&pose, Some("👍 按讚"), true, 1.15, 12.0, 0.8)
            .expect("gundam headless render failed");
        assert!(gundam_headless.chunks_exact(4).filter(|p| p[3] > 0).count() > 300);

        renderer.load_builtin_model(Builtin3DModelKind::Kenshiro);
        let kenshiro_rgba = renderer
            .render_rgba(&pose, Some("✊ 握拳"), false, 1.0, 0.0, 1.0)
            .expect("kenshiro render failed");
        assert!(kenshiro_rgba.chunks_exact(4).filter(|p| p[3] > 0).count() > 500);
    }
}
