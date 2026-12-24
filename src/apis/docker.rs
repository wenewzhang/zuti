use actix_web::{delete, get, post, web, HttpRequest, HttpResponse, Responder};
use bollard::Docker;
use bollard::models::{ContainerCreateResponse, HostConfig, PortBinding, Mount, MountTypeEnum, ContainerCreateBody};
use bollard::query_parameters::{CreateContainerOptions, CreateImageOptions, ListImagesOptions, RemoveImageOptions};
use futures_util::stream::StreamExt;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::utils::admin::{verify_admin_access, validate_token_with_db};
use crate::utils::consts::{FORBID_DIRECTORY, PODMAN_CONTAINER_CONFIG_PATH, REGISTRY_CONF_BACKUP_PATH, REGISTRY_CONF_PATH, ZUTI_SETTING_FILE};
use crate::DbPool;

// ============================================================================
// Task Status Management (In-Memory Storage)
// ============================================================================

lazy_static::lazy_static! {
    static ref PULL_TASKS: Arc<Mutex<HashMap<String, PullTask>>> = 
        Arc::new(Mutex::new(HashMap::new()));
}

/// Task Status
#[derive(Serialize, Clone, Debug)]
pub enum TaskStatus {
    Pending,    // Waiting to execute
    Running,    // Executing
    Completed,  // Completed
    Failed,     // Failed
}

/// Layer download status
#[derive(Serialize, Clone, Debug)]
pub struct LayerStatus {
    pub layer_id: String,
    pub state: LayerState,
    pub current: i64,      // Downloaded bytes
    pub total: i64,        // Total bytes
    pub progress: u8,      // 0-100 for this layer
}

#[derive(Serialize, Clone, Debug)]
pub enum LayerState {
    Waiting,      // Waiting to download
    Downloading,  // Currently downloading
    Extracting,   // Extracting layer
    Complete,     // Download and extract done
}

/// Pull Task Information
#[derive(Serialize, Clone)]
pub struct PullTask {
    pub task_id: String,
    pub image_name: String,
    pub status: TaskStatus,
    pub progress: u8,           // 0-100 overall
    pub current_layer: String,  // Current layer being processed
    pub message: String,        // Status description
    pub total_layers: usize,
    pub completed_layers: usize,
    pub layers: Vec<LayerStatus>, // All layers status
    pub created_at: u64,
    pub updated_at: u64,
}

/// Start Task Request
#[derive(Deserialize)]
pub struct StartPullRequest {
    pub image_name: String,
}

/// Start Task Response
#[derive(Serialize)]
pub struct StartPullResponse {
    pub success: bool,
    pub task_id: String,
    pub message: String,
}

/// Get Task Response
#[derive(Serialize)]
pub struct GetTaskResponse {
    pub success: bool,
    pub task: Option<PullTask>,
    pub message: String,
}

/// List Tasks Response
#[derive(Serialize)]
pub struct ListTasksResponse {
    pub success: bool,
    pub tasks: Vec<PullTask>,
    pub message: String,
}

/// Format image ID: remove "sha256:" prefix and truncate to 12 chars
fn format_short_id(id: &str) -> String {
    let without_prefix = id.strip_prefix("sha256:").unwrap_or(id);
    without_prefix.chars().take(12).collect()
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn update_task<F>(task_id: &str, updater: F)
where
    F: FnOnce(&mut PullTask),
{
    if let Ok(mut tasks) = PULL_TASKS.lock() {
        if let Some(task) = tasks.get_mut(task_id) {
            updater(task);
            task.updated_at = now_secs();
        }
    }
}

// ============================================================================
// Docker Image Related Structures
// ============================================================================

#[derive(Serialize, Deserialize)]
pub struct DockerImage {
    pub id: String,
    pub repo_tags: Vec<String>,
    pub created: i64,
    pub size: i64,
}

#[derive(Serialize)]
pub struct GetImagesResponse {
    pub success: bool,
    pub message: String,
    pub images: Vec<DockerImage>,
}

/// Delete image response
#[derive(Serialize)]
pub struct DeleteImageResponse {
    pub success: bool,
    pub message: String,
    pub deleted: Vec<String>,
}

// ============================================================================
// Search Image Related Structures
// ============================================================================

/// Search image request
#[derive(Deserialize)]
pub struct SearchImageRequest {
    pub image_name: String,
}

/// Search result entry
#[derive(Serialize)]
pub struct SearchResultEntry {
    pub name: String,
    pub stars: String,
    pub official: String,
    pub description: String,
}

/// Search image response
#[derive(Serialize)]
pub struct SearchImageResponse {
    pub success: bool,
    pub message: String,
    pub results: Vec<SearchResultEntry>,
}

// ============================================================================
// API Endpoints
// ============================================================================

/// Search Docker Image via podman (Admin Only)
///
/// # Endpoint
/// POST /docker/search
///
/// # Request Body
/// { "image_name": "nginx" }
///
/// # Response
/// { "success": true, "message": "Found N result(s)", "results": [...] }
#[post("/docker/search")]
pub async fn search_image(
    req: HttpRequest,
    pool: web::Data<DbPool>,
    body: web::Json<SearchImageRequest>,
) -> impl Responder {
    // 1. Verify admin access
    if let Err(response) = validate_token_with_db(&req, &pool).await {
        return response;
    }
    let image_name = body.image_name.trim();
    if image_name.is_empty() {
        return HttpResponse::BadRequest().json(SearchImageResponse {
            success: false,
            message: "Image name is required".to_string(),
            results: vec![],
        });
    }

    let output = match Command::new("podman")
        .arg("search")
        .arg("--format")
        .arg("json")
        .arg(image_name)
        .output()
    {
        Ok(output) => output,
        Err(e) => {
            return HttpResponse::InternalServerError().json(SearchImageResponse {
                success: false,
                message: format!("Failed to execute podman search: {}", e),
                results: vec![],
            });
        }
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return HttpResponse::InternalServerError().json(SearchImageResponse {
            success: false,
            message: format!("podman search failed: {}", stderr),
            results: vec![],
        });
    }

    let stdout = String::from_utf8_lossy(&output.stdout);

    #[derive(Deserialize)]
    struct PodmanSearchItem {
        #[serde(alias = "Name")]
        name: String,
        #[serde(alias = "Stars")]
        stars: i64,
        #[serde(alias = "Official")]
        official: String,
        #[serde(alias = "Description")]
        description: String,
    }

    let podman_results: Vec<PodmanSearchItem> = match serde_json::from_str(&stdout) {
        Ok(r) => r,
        Err(e) => {
            return HttpResponse::InternalServerError().json(SearchImageResponse {
                success: false,
                message: format!("Failed to parse podman search output: {}", e),
                results: vec![],
            });
        }
    };

    let results: Vec<SearchResultEntry> = podman_results
        .into_iter()
        .map(|r| SearchResultEntry {
            name: r.name,
            stars: r.stars.to_string(),
            official: r.official,
            description: r.description.chars().take(500).collect(),
        })
        .collect();

    HttpResponse::Ok().json(SearchImageResponse {
        success: true,
        message: format!("Found {} result(s)", results.len()),
        results,
    })
}

/// Get Docker Image List (Admin Only)
#[get("/docker/get_images")]
pub async fn get_images(req: HttpRequest, pool: web::Data<DbPool>) -> impl Responder {
    // 1. Verify admin access
    if let Err(response) = validate_token_with_db(&req, &pool).await {
        return response;
    }

    let docker = match Docker::connect_with_local_defaults() {
        Ok(docker) => docker,
        Err(e) => {
            return HttpResponse::InternalServerError().json(GetImagesResponse {
                success: false,
                message: format!("Failed to connect to Docker: {}", e),
                images: vec![],
            });
        }
    };

    let options = Some(ListImagesOptions {
        all: true,
        ..Default::default()
    });

    match docker.list_images(options).await {
        Ok(images) => {
            let docker_images: Vec<DockerImage> = images
                .into_iter()
                .map(|img| DockerImage {
                    id: format_short_id(&img.id),
                    repo_tags: img.repo_tags,
                    created: img.created,
                    size: img.size,
                })
                .collect();

            HttpResponse::Ok().json(GetImagesResponse {
                success: true,
                message: "Images retrieved successfully".to_string(),
                images: docker_images,
            })
        }
        Err(e) => HttpResponse::InternalServerError().json(GetImagesResponse {
            success: false,
            message: format!("Failed to list images: {}", e),
            images: vec![],
        }),
    }
}

/// Delete Docker Image by short ID (Admin Only)
///
/// # Endpoint
/// DELETE /docker/delete_image/{short_id}
///
/// # Path Parameters
/// - `short_id`: First 12 characters of sha256 image ID
///
/// # Response
/// { "success": true, "message": "Image deleted", "deleted": ["sha256:xxx..."] }
#[delete("/docker/delete_image/{short_id}")]
pub async fn delete_image(
    req: HttpRequest,
    pool: web::Data<DbPool>,
    path: web::Path<String>,
) -> impl Responder {
    // 1. Verify admin
    let _admin_username = match verify_admin_access(&req, &pool).await {
        Ok(username) => username,
        Err(response) => return response,
    };

    let short_id = path.into_inner();

    // 2. Validate short_id length
    if short_id.len() != 12 {
        return HttpResponse::BadRequest().json(DeleteImageResponse {
            success: false,
            message: "Invalid image ID format, expected 12 characters".to_string(),
            deleted: vec![],
        });
    }

    // 3. Connect to Docker/Podman
    let docker = match Docker::connect_with_local_defaults() {
        Ok(d) => d,
        Err(e) => {
            return HttpResponse::InternalServerError().json(DeleteImageResponse {
                success: false,
                message: format!("Failed to connect to Docker: {}", e),
                deleted: vec![],
            });
        }
    };

    // 4. Find full image ID by short ID
    let images = match docker.list_images(Some(ListImagesOptions { all: true, ..Default::default() })).await {
        Ok(imgs) => imgs,
        Err(e) => {
            return HttpResponse::InternalServerError().json(DeleteImageResponse {
                success: false,
                message: format!("Failed to list images: {}", e),
                deleted: vec![],
            });
        }
    };

    // Find matching image
    let full_id = images
        .into_iter()
        .find(|img| {
            let img_short_id = format_short_id(&img.id);
            img_short_id == short_id
        })
        .map(|img| img.id);

    let full_id = match full_id {
        Some(id) => id,
        None => {
            return HttpResponse::NotFound().json(DeleteImageResponse {
                success: false,
                message: format!("Image with ID '{}' not found", short_id),
                deleted: vec![],
            });
        }
    };

    // 5. Delete image
    let options = Some(RemoveImageOptions {
        force: false,
        ..Default::default()
    });

    match docker.remove_image(&full_id, options, None).await {
        Ok(deleted_images) => {
            let deleted_ids: Vec<String> = deleted_images
                .into_iter()
                .filter_map(|d| d.deleted.or(d.untagged))
                .collect();

            HttpResponse::Ok().json(DeleteImageResponse {
                success: true,
                message: format!("Image '{}' deleted successfully", short_id),
                deleted: deleted_ids,
            })
        }
        Err(e) => {
            HttpResponse::InternalServerError().json(DeleteImageResponse {
                success: false,
                message: format!("Failed to delete image: {}", e),
                deleted: vec![],
            })
        }
    }
}

/// Start Image Pull Task (Async, Polling)
///
/// # Endpoint
/// POST /docker/pull_image/start
///
/// # Request Body
/// { "image_name": "nginx:latest" }
///
/// # Response
/// { "success": true, "task_id": "uuid", "message": "Task created" }
#[post("/docker/pull_image/start")]
pub async fn start_pull_image(
    req: HttpRequest,
    pool: web::Data<DbPool>,
    body: web::Json<StartPullRequest>,
) -> impl Responder {
    // 1. Verify admin
    let _admin_username = match verify_admin_access(&req, &pool).await {
        Ok(username) => username,
        Err(response) => return response,
    };

    // 2. Create task
    let task_id = uuid::Uuid::new_v4().to_string();
    let now = now_secs();
    let image_name = body.image_name.trim().to_string();

    let task = PullTask {
        task_id: task_id.clone(),
        image_name: image_name.clone(),
        status: TaskStatus::Pending,
        progress: 0,
        current_layer: String::new(),
        message: "Waiting to execute".to_string(),
        total_layers: 0,
        completed_layers: 0,
        layers: Vec::new(),
        created_at: now,
        updated_at: now,
    };

    PULL_TASKS.lock().unwrap().insert(task_id.clone(), task);

    // 3. Start background task
    let task_id_clone = task_id.clone();
    actix_web::rt::spawn(async move {
        execute_pull_task(task_id_clone, image_name).await;
    });

    HttpResponse::Ok().json(StartPullResponse {
        success: true,
        task_id,
        message: "Task created, use task_id to poll for progress".to_string(),
    })
}

/// Get Pull Task Status (Polling API)
///
/// # Endpoint
/// GET /docker/pull_image/task/{task_id}
#[get("/docker/pull_image/task/{task_id}")]
pub async fn get_pull_task(
    req: HttpRequest,
    pool: web::Data<DbPool>,
    path: web::Path<String>,
) -> impl Responder {
    let _admin_username = match verify_admin_access(&req, &pool).await {
        Ok(username) => username,
        Err(response) => return response,
    };

    let task_id = path.into_inner();

    match PULL_TASKS.lock().unwrap().get(&task_id) {
        Some(task) => HttpResponse::Ok().json(GetTaskResponse {
            success: true,
            task: Some(task.clone()),
            message: "Task found".to_string(),
        }),
        None => HttpResponse::NotFound().json(GetTaskResponse {
            success: false,
            task: None,
            message: "Task not found".to_string(),
        }),
    }
}

/// List All Pull Tasks
///
/// # Endpoint
/// GET /docker/pull_image/tasks
#[get("/docker/pull_image/tasks")]
pub async fn list_pull_tasks(req: HttpRequest, pool: web::Data<DbPool>) -> impl Responder {
    let _admin_username = match verify_admin_access(&req, &pool).await {
        Ok(username) => username,
        Err(response) => return response,
    };

    let tasks: Vec<PullTask> = PULL_TASKS
        .lock()
        .unwrap()
        .values()
        .cloned()
        .collect();

    let count = tasks.len();
    HttpResponse::Ok().json(ListTasksResponse {
        success: true,
        tasks,
        message: format!("Found {} tasks", count),
    })
}

// ============================================================================
// Background Task Execution
// ============================================================================

async fn execute_pull_task(task_id: String, image_name: String) {
    // Update status to running
    update_task(&task_id, |t| {
        t.status = TaskStatus::Running;
        t.message = "Connecting to Docker/Podman...".to_string();
        t.progress = 5;
    });

    // Connect to Docker/Podman
    let docker = match Docker::connect_with_local_defaults() {
        Ok(d) => d,
        Err(e) => {
            update_task(&task_id, |t| {
                t.status = TaskStatus::Failed;
                t.message = format!("Connection failed: {}", e);
                t.progress = 0;
            });
            return;
        }
    };

    // Parse image name
    let (repo, tag) = if image_name.contains(':') {
        let parts: Vec<&str> = image_name.splitn(2, ':').collect();
        (parts[0].to_string(), parts[1].to_string())
    } else {
        (image_name.clone(), "latest".to_string())
    };

    update_task(&task_id, |t| {
        t.message = format!("Starting pull {}:{} ...", repo, tag);
        t.progress = 5;
    });

    // Create pull options
    let options = Some(CreateImageOptions {
        from_image: Some(repo),
        tag: Some(tag),
        ..Default::default()
    });

    // Execute pull with layer tracking
    let mut stream = docker.create_image(options, None, None);
    let mut last_status = String::new();

    while let Some(result) = stream.next().await {
        match result {
            Ok(status) => {
                // Update status message
                if let Some(status_str) = &status.status {
                    last_status = status_str.clone();
                }

                // Get layer ID
                let layer_id = status.id.clone().unwrap_or_default();

                // Update layer tracking and calculate overall progress
                update_task(&task_id, |t| {
                    // Find or create layer entry
                    let layer_index = t.layers.iter().position(|l| l.layer_id == layer_id);
                    
                    let layer_state = match status.status.as_deref() {
                        Some(s) if s.contains("Pulling fs layer") => Some(LayerState::Waiting),
                        Some(s) if s.contains("Downloading") => Some(LayerState::Downloading),
                        Some(s) if s.contains("Extracting") => Some(LayerState::Extracting),
                        Some(s) if s.contains("Pull complete") || s.contains("Already exists") => Some(LayerState::Complete),
                        _ => None,
                    };

                    if let Some(state) = layer_state {
                        // Calculate layer progress from progress_detail
                        let (current, total, layer_progress) = status.progress_detail.as_ref()
                            .and_then(|d| {
                                match (d.current, d.total) {
                                    (Some(c), Some(tot)) if tot > 0 => {
                                        let prog = ((c as f64 / tot as f64) * 100.0) as u8;
                                        Some((c, tot, prog))
                                    }
                                    _ => None
                                }
                            })
                            .unwrap_or((0, 0, match state {
                                LayerState::Waiting => 0,
                                LayerState::Downloading => 50,
                                LayerState::Extracting => 90,
                                LayerState::Complete => 100,
                            }));

                        if let Some(index) = layer_index {
                            // Update existing layer
                            t.layers[index].state = state.clone();
                            t.layers[index].current = current;
                            t.layers[index].total = total;
                            t.layers[index].progress = layer_progress;
                        } else if !layer_id.is_empty() {
                            // Add new layer
                            t.layers.push(LayerStatus {
                                layer_id: layer_id.clone(),
                                state: state.clone(),
                                current,
                                total,
                                progress: layer_progress,
                            });
                            t.total_layers = t.layers.len();
                        }

                        // Count completed layers
                        t.completed_layers = t.layers.iter()
                            .filter(|l| matches!(l.state, LayerState::Complete))
                            .count();

                        // Calculate overall progress
                        t.progress = calculate_overall_progress(t);
                        t.current_layer = layer_id;
                    }

                    t.message = last_status.clone();
                });

                // Check for errors
                if status.error_detail.is_some() {
                    update_task(&task_id, |t| {
                        t.status = TaskStatus::Failed;
                        t.message = format!("Pull failed: {:?}", status.error_detail);
                    });
                    return;
                }
            }
            Err(e) => {
                update_task(&task_id, |t| {
                    t.status = TaskStatus::Failed;
                    t.message = format!("Pull error: {}", e);
                });
                return;
            }
        }
    }

    // Complete
    update_task(&task_id, |t| {
        t.status = TaskStatus::Completed;
        t.message = format!("Image pulled successfully: {}", last_status);
        t.progress = 100;
        t.completed_layers = t.total_layers;
        t.current_layer = String::new();
    });
}

/// Calculate overall progress based on all layers
/// Weighted formula: completed_layers * 100% + downloading_layer_progress
fn calculate_overall_progress(task: &PullTask) -> u8 {
    if task.total_layers == 0 {
        return 5; // Initial phase
    }

    // Weight distribution:
    // - Complete layers: 100% each
    // - Downloading layers: progress varies (0-90%)
    // - Extracting layers: 95% each
    // - Waiting layers: 0%
    
    let total_weight: f64 = task.total_layers as f64 * 100.0;
    let mut accumulated_weight: f64 = 0.0;

    for layer in &task.layers {
        accumulated_weight += match layer.state {
            LayerState::Complete => 100.0,
            LayerState::Extracting => 95.0,
            LayerState::Downloading => layer.progress as f64 * 0.9, // Max 90% during download
            LayerState::Waiting => 0.0,
        };
    }

    // Calculate percentage (5-100 range)
    let progress = (accumulated_weight / total_weight * 95.0) as u8 + 5;
    progress.min(100)
}

// ============================================================================
// Create Container Related Structures
// ============================================================================

/// Port mapping configuration
#[derive(Serialize, Deserialize, Debug)]
pub struct PortMapping {
    /// Host port (e.g., "8080")
    pub host_port: String,
    /// Container port (e.g., "80/tcp")
    pub container_port: String,
}

/// Volume mount configuration
#[derive(Serialize, Deserialize, Debug)]
pub struct VolumeMount {
    /// Host path (e.g., "/data/myapp")
    pub host_path: String,
    /// Container path (e.g., "/app/data")
    pub container_path: String,
    /// Read-only mount
    #[serde(default)]
    pub read_only: bool,
}

/// Create Container Request
/// 
/// # Fields
/// - `image`: Docker image name (e.g., "nginx:latest", "ubuntu:22.04")
/// - `name`: Optional container name
/// - `cmd`: Optional command to run (e.g., ["echo", "hello"])
/// - `env`: Optional environment variables (e.g., {"KEY": "value"})
/// - `ports`: Optional port mappings (host_port -> container_port)
/// - `volumes`: Optional volume mounts
/// - `network_mode`: Optional Docker network mode, e.g. "host", "bridge", "none"
/// - `restart_policy`: Optional restart policy ("no", "always", "unless-stopped", "on-failure")
/// - `auto_start`: Whether to start the container immediately (default: true)
#[derive(Serialize, Deserialize, Debug)]
pub struct CreateContainerRequest {
    /// Docker image name (required)
    pub image: String,
    /// Container name (optional, auto-generated if not provided)
    #[serde(default)]
    pub name: Option<String>,
    /// Command to run (optional)
    #[serde(default)]
    pub cmd: Option<Vec<String>>,
    /// Environment variables (optional)
    #[serde(default)]
    pub env: Option<HashMap<String, String>>,
    /// Port mappings (optional)
    #[serde(default)]
    pub ports: Option<Vec<PortMapping>>,
    /// Volume mounts (optional)
    #[serde(default)]
    pub volumes: Option<Vec<VolumeMount>>,
    /// Docker network mode (optional, e.g. "host", "bridge", "none")
    #[serde(default)]
    pub network_mode: Option<String>,
    /// Restart policy: "no", "always", "unless-stopped", "on-failure" (default: "no")
    #[serde(default = "default_restart_policy")]
    pub restart_policy: String,
    /// Auto start container after creation (default: true)
    #[serde(default = "default_auto_start")]
    pub auto_start: bool,
}

fn default_restart_policy() -> String {
    "no".to_string()
}

fn default_auto_start() -> bool {
    true
}

/// Create Container Response
#[derive(Serialize)]
pub struct CreateContainerResponse {
    pub success: bool,
    pub message: String,
    pub container_id: Option<String>,
    pub warnings: Option<Vec<String>>,
}

/// Validate restart policy
fn validate_restart_policy(policy: &str) -> Result<(), String> {
    match policy {
        "no" | "always" | "unless-stopped" | "on-failure" => Ok(()),
        _ => Err(format!("Invalid restart policy: {}. Valid values: no, always, unless-stopped, on-failure", policy)),
    }
}

/// Normalize the optional network mode: trim whitespace and treat empty as None.
fn normalized_network_mode(mode: &Option<String>) -> Option<String> {
    mode.as_ref().and_then(|m| {
        let trimmed = m.trim();
        if trimmed.is_empty() { None } else { Some(trimmed.to_string()) }
    })
}

/// Create Docker Container (Admin Only)
///
/// # Endpoint
/// POST /docker/create_container
///
/// # Request Body Example
/// ```json
/// {
///     "image": "nginx:latest",
///     "name": "my-nginx",
///     "cmd": null,
///     "env": {"NGINX_HOST": "example.com"},
///     "ports": [{"host_port": "8080", "container_port": "80/tcp"}],
///     "volumes": [{"host_path": "/data/nginx", "container_path": "/usr/share/nginx/html", "read_only": false}],
///     "network_mode": "host",
///     "restart_policy": "always",
///     "auto_start": true
/// }
/// ```
///
/// # Network mode
/// `network_mode` accepts standard Docker values such as "bridge", "host", "none",
/// "container:<name|id>", or a custom network name. When "host" is used, port
/// mappings (`ports`) are ignored by Docker and should be omitted.
///
/// # Response
/// ```json
/// {
///     "success": true,
///     "message": "Container created successfully",
///     "container_id": "abc123...",
///     "warnings": []
/// }
/// ```
#[post("/docker/create_container")]
pub async fn create_container(
    req: HttpRequest,
    pool: web::Data<DbPool>,
    body: web::Json<CreateContainerRequest>,
) -> impl Responder {
    // 1. Verify admin access
    let _admin_username = match verify_admin_access(&req, &pool).await {
        Ok(username) => username,
        Err(response) => return response,
    };

    // 2. Validate request
    let req_body = body.into_inner();
    
    if req_body.image.trim().is_empty() {
        return HttpResponse::BadRequest().json(CreateContainerResponse {
            success: false,
            message: "Image name is required".to_string(),
            container_id: None,
            warnings: None,
        });
    }

    if let Err(e) = validate_restart_policy(&req_body.restart_policy) {
        return HttpResponse::BadRequest().json(CreateContainerResponse {
            success: false,
            message: e,
            container_id: None,
            warnings: None,
        });
    }

    // Reject port mappings when network_mode is "host" (Docker ignores -p in host mode)
    let network_mode = normalized_network_mode(&req_body.network_mode);
    if network_mode.as_deref() == Some("host") {
        let has_ports = req_body.ports.as_ref().map_or(false, |p| !p.is_empty());
        if has_ports {
            return HttpResponse::BadRequest().json(CreateContainerResponse {
                success: false,
                message: "Port mappings cannot be used with network_mode 'host'".to_string(),
                container_id: None,
                warnings: None,
            });
        }
    }

    // 3. Validate volume host paths: forbidden directory, existence and readability
    if let Some(volumes) = &req_body.volumes {
        for vol in volumes {
            if let Err(e) = validate_volume_host_path(&vol.host_path) {
                return HttpResponse::BadRequest().json(CreateContainerResponse {
                    success: false,
                    message: e,
                    container_id: None,
                    warnings: None,
                });
            }
        }
    }

    // 4. Connect to Docker
    let docker = match Docker::connect_with_local_defaults() {
        Ok(d) => d,
        Err(e) => {
            return HttpResponse::InternalServerError().json(CreateContainerResponse {
                success: false,
                message: format!("Failed to connect to Docker: {}", e),
                container_id: None,
                warnings: None,
            });
        }
    };

    // 5. Check if image exists locally
    let image_name = req_body.image.trim().to_string();
    let image_exists = match docker.list_images(Some(ListImagesOptions {
        all: true,
        ..Default::default()
    })).await {
        Ok(images) => images.iter().any(|img| {
            img.repo_tags.iter().any(|tag| {
                tag == &image_name || tag.starts_with(&format!("{}:", image_name))
            })
        }),
        Err(_) => false,
    };

    if !image_exists {
        return HttpResponse::BadRequest().json(CreateContainerResponse {
            success: false,
            message: format!("Image '{}' not found locally. Please pull the image first using /docker/pull_image/start", image_name),
            container_id: None,
            warnings: None,
        });
    }

    // 6. Build container configuration
    let cmd = req_body.cmd.clone();
    
    // Set environment variables
    let env: Option<Vec<String>> = req_body.env.as_ref().map(|env_map| {
        env_map
            .iter()
            .map(|(k, v)| format!("{}={}", k, v))
            .collect()
    });

    // Build port bindings and exposed ports.
    // Docker ignores -p when the container uses host networking, so skip port
    // configuration in that case.
    let mut port_bindings: HashMap<String, Option<Vec<PortBinding>>> = HashMap::new();
    let mut exposed_ports: Option<Vec<String>> = None;
    let is_host_network = network_mode.as_deref() == Some("host");

    if !is_host_network {
        if let Some(ports) = &req_body.ports {
            let mut exposed = Vec::new();
            for port_mapping in ports {
                let container_port = &port_mapping.container_port;
                let host_port = &port_mapping.host_port;

                port_bindings.insert(
                    container_port.clone(),
                    Some(vec![PortBinding {
                        host_ip: Some("0.0.0.0".to_string()),
                        host_port: Some(host_port.clone()),
                    }]),
                );
                exposed.push(container_port.clone());
            }
            if !exposed.is_empty() {
                exposed_ports = Some(exposed);
            }
        }
    }

    // Build mounts
    let mounts: Option<Vec<Mount>> = req_body.volumes.as_ref().map(|volumes| {
        volumes
            .iter()
            .map(|vol| Mount {
                target: Some(vol.container_path.clone()),
                source: Some(vol.host_path.clone()),
                typ: Some(MountTypeEnum::BIND),
                read_only: Some(vol.read_only),
                ..Default::default()
            })
            .collect()
    });

    // Build host config
    let mut host_config = HostConfig {
        port_bindings: if port_bindings.is_empty() {
            None
        } else {
            Some(port_bindings)
        },
        mounts,
        network_mode,
        ..Default::default()
    };

    // Set restart policy
    match req_body.restart_policy.as_str() {
        "always" => {
            host_config.restart_policy = Some(bollard::models::RestartPolicy {
                name: Some(bollard::models::RestartPolicyNameEnum::ALWAYS),
                maximum_retry_count: None,
            });
        }
        "unless-stopped" => {
            host_config.restart_policy = Some(bollard::models::RestartPolicy {
                name: Some(bollard::models::RestartPolicyNameEnum::UNLESS_STOPPED),
                maximum_retry_count: None,
            });
        }
        "on-failure" => {
            host_config.restart_policy = Some(bollard::models::RestartPolicy {
                name: Some(bollard::models::RestartPolicyNameEnum::ON_FAILURE),
                maximum_retry_count: Some(5),
            });
        }
        _ => {
            // "no" - no restart policy
            host_config.restart_policy = Some(bollard::models::RestartPolicy {
                name: Some(bollard::models::RestartPolicyNameEnum::EMPTY),
                maximum_retry_count: None,
            });
        }
    }

    // Build container create body
    let config = ContainerCreateBody {
        image: Some(image_name.clone()),
        cmd,
        env,
        exposed_ports,
        host_config: Some(host_config),
        ..Default::default()
    };

    // 7. Create container
    let options = CreateContainerOptions {
        name: req_body.name.clone(),
        ..Default::default()
    };

    match docker.create_container(Some(options), config).await {
        Ok(ContainerCreateResponse { id, warnings }) => {
            let short_id = format_short_id(&id);
            let note_id = format!("{}-{}-{}", now_secs(), short_id, image_name.replace('/', "_"));
            
            // Save req_body to config file
            let config_dir = Path::new(PODMAN_CONTAINER_CONFIG_PATH);
            if !config_dir.exists() {
                if let Err(e) = fs::create_dir_all(config_dir) {
                    eprintln!("Failed to create container config directory {}: {}", PODMAN_CONTAINER_CONFIG_PATH, e);
                }
            }
            let config_path = config_dir.join(format!("{}.json", &note_id));
            match serde_json::to_string_pretty(&req_body) {
                Ok(json_str) => {
                    if let Err(e) = fs::write(&config_path, json_str) {
                        eprintln!("Failed to write container config to {}: {}", config_path.display(), e);
                    }
                }
                Err(e) => {
                    eprintln!("Failed to serialize container config: {}", e);
                }
            }
            
            // 8. Auto start container if requested
            if req_body.auto_start {
                match docker.start_container(&id, None).await {
                    Ok(_) => {
                        HttpResponse::Ok().json(CreateContainerResponse {
                            success: true,
                            message: format!("Container '{}' created and started successfully", short_id),
                            container_id: Some(id),
                            warnings: if warnings.is_empty() { None } else { Some(warnings) },
                        })
                    }
                    Err(e) => {
                        // Container created but failed to start
                        HttpResponse::Ok().json(CreateContainerResponse {
                            success: true,
                            message: format!(
                                "Container '{}' created successfully but failed to start: {}. Start manually with: docker start {}",
                                short_id, e, short_id
                            ),
                            container_id: Some(id),
                            warnings: if warnings.is_empty() { 
                                Some(vec![format!("Failed to start: {}", e)]) 
                            } else { 
                                Some([warnings, vec![format!("Failed to start: {}", e)]].concat()) 
                            },
                        })
                    }
                }
            } else {
                HttpResponse::Ok().json(CreateContainerResponse {
                    success: true,
                    message: format!("Container '{}' created successfully (not started)", short_id),
                    container_id: Some(id),
                    warnings: if warnings.is_empty() { None } else { Some(warnings) },
                })
            }
        }
        Err(e) => HttpResponse::InternalServerError().json(CreateContainerResponse {
            success: false,
            message: format!("Failed to create container: {}", e),
            container_id: None,
            warnings: None,
        }),
    }
}

/// Registry mirror configuration entry
#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct RegistryMirrorEntry {
    /// Registry prefix to match (e.g., "docker.io")
    pub prefix: String,
    /// Mirror location (e.g., "docker.nju.edu.cn")
    pub location: String,
    /// Whether to allow insecure (http) connection
    #[serde(default)]
    pub insecure: bool,
}

/// Add/Update registry mirror request
#[derive(Deserialize, Debug)]
pub struct SetRegistryRequest {
    /// Registry prefix (e.g., "docker.io", "docker.io/library")
    pub prefix: String,
    /// Mirror location (e.g., "docker.nju.edu.cn", "hub-mirror.c.163.com")
    pub location: String,
    /// Allow insecure http connection
    #[serde(default)]
    pub insecure: bool,
}

/// Registry response
#[derive(Serialize)]
pub struct RegistryResponse {
    pub success: bool,
    pub message: String,
    pub registries: Option<Vec<RegistryMirrorEntry>>,
}

/// Read existing registry configuration
fn read_registry_config() -> Result<String, String> {
    if Path::new(REGISTRY_CONF_PATH).exists() {
        fs::read_to_string(REGISTRY_CONF_PATH)
            .map_err(|e| format!("Failed to read registry config: {}", e))
    } else {
        Ok(String::new())
    }
}

/// Add or update registry (primary only, mirrors managed separately)
/// 
/// # Endpoint
/// POST /docker/setting/registry
///
/// # Request Body
/// ```json
/// {
///     "prefix": "docker.io",
///     "location": "docker.nju.edu.cn",
///     "insecure": false
/// }
/// ```
#[post("/docker/setting/registry")]
pub async fn set_registry(
    req: HttpRequest,
    pool: web::Data<DbPool>,
    body: web::Json<SetRegistryRequest>,
) -> impl Responder {
    // 1. Verify admin access
    let _admin_username = match verify_admin_access(&req, &pool).await {
        Ok(username) => username,
        Err(response) => return response,
    };

    // 2. Validate request
    let req_body = body.into_inner();
    let prefix = req_body.prefix.trim();
    let location = req_body.location.trim();

    if prefix.is_empty() {
        return HttpResponse::BadRequest().json(RegistryResponse {
            success: false,
            message: "Prefix is required".to_string(),
            registries: None,
        });
    }

    if location.is_empty() {
        return HttpResponse::BadRequest().json(RegistryResponse {
            success: false,
            message: "Location is required".to_string(),
            registries: None,
        });
    }

    // 3. Ensure /etc/containers directory exists
    let conf_dir = Path::new("/etc/containers");
    if !conf_dir.exists() {
        match fs::create_dir_all(conf_dir) {
            Ok(_) => {},
            Err(e) => {
                return HttpResponse::InternalServerError().json(RegistryResponse {
                    success: false,
                    message: format!("Failed to create /etc/containers directory: {}", e),
                    registries: None,
                });
            }
        }
    }

    // 4. Backup existing config if exists
    if Path::new(REGISTRY_CONF_PATH).exists() {
        if let Err(e) = fs::copy(REGISTRY_CONF_PATH, REGISTRY_CONF_BACKUP_PATH) {
            return HttpResponse::InternalServerError().json(RegistryResponse {
                success: false,
                message: format!("Failed to backup registry config: {}", e),
                registries: None,
            });
        }
    }

    // 5. Build new config with only the current registry entry
    let registry = RegistryMirrorEntry {
        prefix: prefix.to_string(),
        location: location.to_string(),
        insecure: req_body.insecure,
    };
    let registries = vec![registry.clone()];

    let new_groups = vec![MirrorGroup {
        prefix: registry.prefix.clone(),
        primary: MirrorEntry {
            location: registry.location.clone(),
            insecure: registry.insecure,
        },
        mirrors: vec![],
    }];

    // 9. Write to file
    let new_content = generate_config_from_groups(&new_groups);
    let mut file = match fs::File::create(REGISTRY_CONF_PATH) {
        Ok(f) => f,
        Err(e) => {
            return HttpResponse::InternalServerError().json(RegistryResponse {
                success: false,
                message: format!("Failed to create registry config file: {}", e),
                registries: None,
            });
        }
    };

    if let Err(e) = file.write_all(new_content.as_bytes()) {
        return HttpResponse::InternalServerError().json(RegistryResponse {
            success: false,
            message: format!("Failed to write registry config: {}", e),
            registries: None,
        });
    }

    HttpResponse::Ok().json(RegistryResponse {
        success: true,
        message: format!("Registry '{}' -> '{}' configured successfully", prefix, location),
        registries: Some(registries),
    })
}

/// Get all primary registries (no mirrors)
///
/// # Endpoint
/// GET /docker/setting/registry
#[get("/docker/setting/registry")]
pub async fn get_registries(
    req: HttpRequest,
    pool: web::Data<DbPool>,
) -> impl Responder {
    // 1. Verify admin access
    if let Err(response) = validate_token_with_db(&req, &pool).await {
        return response;
    }

    // 2. Read config
    let content = match read_registry_config() {
        Ok(c) => c,
        Err(e) => {
            return HttpResponse::InternalServerError().json(RegistryResponse {
                success: false,
                message: e,
                registries: None,
            });
        }
    };

    if content.is_empty() {
        return HttpResponse::Ok().json(RegistryResponse {
            success: true,
            message: "No registries configured".to_string(),
            registries: Some(vec![]),
        });
    }

    // 3. Parse only primary registries
    let groups = parse_mirror_groups(&content);
    let registries: Vec<RegistryMirrorEntry> = groups.iter().map(|g| RegistryMirrorEntry {
        prefix: g.prefix.clone(),
        location: g.primary.location.clone(),
        insecure: g.primary.insecure,
    }).collect();

    HttpResponse::Ok().json(RegistryResponse {
        success: true,
        message: format!("Found {} registry(s)", registries.len()),
        registries: Some(registries),
    })
}

/// Delete registry by prefix (keeps mirrors)
///
/// # Endpoint
/// DELETE /docker/setting/registry/{prefix}
#[delete("/docker/setting/registry/{prefix}")]
pub async fn delete_registry(
    req: HttpRequest,
    pool: web::Data<DbPool>,
    path: web::Path<String>,
) -> impl Responder {
    // 1. Verify admin access
    let _admin_username = match verify_admin_access(&req, &pool).await {
        Ok(username) => username,
        Err(response) => return response,
    };

    // 2. Get prefix
    let prefix = path.into_inner().trim().to_string();

    if prefix.is_empty() {
        return HttpResponse::BadRequest().json(RegistryResponse {
            success: false,
            message: "Prefix is required".to_string(),
            registries: None,
        });
    }

    // 3. Read existing config
    let existing_content = match read_registry_config() {
        Ok(c) => c,
        Err(e) => {
            return HttpResponse::InternalServerError().json(RegistryResponse {
                success: false,
                message: e,
                registries: None,
            });
        }
    };

    let groups = parse_mirror_groups(&existing_content);
    let original_len = groups.len();

    // 4. Filter out the registry with matching prefix
    let new_groups: Vec<MirrorGroup> = groups.into_iter()
        .filter(|g| g.prefix != prefix)
        .collect();

    if new_groups.len() == original_len {
        return HttpResponse::NotFound().json(RegistryResponse {
            success: false,
            message: format!("Registry with prefix '{}' not found", prefix),
            registries: None,
        });
    }

    // 5. Build remaining registries list for response
    let registries: Vec<RegistryMirrorEntry> = new_groups.iter().map(|g| RegistryMirrorEntry {
        prefix: g.prefix.clone(),
        location: g.primary.location.clone(),
        insecure: g.primary.insecure,
    }).collect();

    // 6. Backup and write new config
    if let Err(e) = fs::copy(REGISTRY_CONF_PATH, REGISTRY_CONF_BACKUP_PATH) {
        return HttpResponse::InternalServerError().json(RegistryResponse {
            success: false,
            message: format!("Failed to backup registry config: {}", e),
            registries: None,
        });
    }

    let new_content = generate_config_from_groups(&new_groups);
    if let Err(e) = fs::write(REGISTRY_CONF_PATH, new_content) {
        return HttpResponse::InternalServerError().json(RegistryResponse {
            success: false,
            message: format!("Failed to write registry config: {}", e),
            registries: None,
        });
    }

    HttpResponse::Ok().json(RegistryResponse {
        success: true,
        message: format!("Registry with prefix '{}' deleted successfully", prefix),
        registries: Some(registries),
    })
}

// ============================================================================
// Registry Mirror Management (for [[registry.mirror]] blocks)
// ============================================================================

/// Add mirror request - adds a mirror to existing registry
#[derive(Deserialize, Debug)]
pub struct AddMirrorRequest {
    /// Mirror location (e.g., "hub-mirror.c.163.com")
    pub location: String,
    /// Allow insecure http connection
    #[serde(default)]
    pub insecure: bool,
}

/// Mirror entry in group
#[derive(Serialize, Debug, Clone)]
pub struct MirrorEntry {
    pub location: String,
    pub insecure: bool,
}

/// Mirrors grouped by prefix
#[derive(Serialize, Debug)]
pub struct MirrorGroup {
    pub prefix: String,
    pub primary: MirrorEntry,
    pub mirrors: Vec<MirrorEntry>,
}

/// Mirror list response
#[derive(Serialize)]
pub struct MirrorListResponse {
    pub success: bool,
    pub message: String,
    pub groups: Option<Vec<MirrorGroup>>,
}

/// Add mirror response
#[derive(Serialize)]
pub struct AddMirrorResponse {
    pub success: bool,
    pub message: String,
}

/// TOML config structures for serde
#[derive(Debug, Deserialize, Serialize)]
struct TomlMirror {
    location: String,
    #[serde(default)]
    insecure: bool,
}

#[derive(Debug, Deserialize, Serialize)]
struct TomlRegistry {
    prefix: String,
    location: String,
    #[serde(default)]
    insecure: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    mirror: Vec<TomlMirror>,
}

#[derive(Debug, Deserialize, Serialize, Default)]
struct TomlConfig {
    #[serde(rename = "unqualified-search-registries", default)]
    unqualified_search_registries: Vec<String>,
    #[serde(default)]
    registry: Vec<TomlRegistry>,
}

/// Parse registry config into groups (primary + mirrors) using toml crate
fn parse_mirror_groups(content: &str) -> Vec<MirrorGroup> {
    if content.trim().is_empty() {
        return Vec::new();
    }

    let config: TomlConfig = match toml::from_str(content) {
        Ok(c) => c,
        Err(e) => {
            log::warn!("Failed to parse registry config as TOML: {}, falling back to empty", e);
            return Vec::new();
        }
    };

    config
        .registry
        .into_iter()
        .map(|reg| MirrorGroup {
            prefix: reg.prefix.clone(),
            primary: MirrorEntry {
                location: reg.location,
                insecure: reg.insecure,
            },
            mirrors: reg
                .mirror
                .into_iter()
                .map(|m| MirrorEntry {
                    location: m.location,
                    insecure: m.insecure,
                })
                .collect(),
        })
        .collect()
}

/// Generate config from mirror groups using toml crate
fn generate_config_from_groups(groups: &[MirrorGroup]) -> String {
    let config = TomlConfig {
        unqualified_search_registries: groups.iter().map(|g| g.prefix.clone()).collect(),
        registry: groups
            .iter()
            .map(|g| TomlRegistry {
                prefix: g.prefix.clone(),
                location: g.primary.location.clone(),
                insecure: g.primary.insecure,
                mirror: g
                    .mirrors
                    .iter()
                    .map(|m| TomlMirror {
                        location: m.location.clone(),
                        insecure: m.insecure,
                    })
                    .collect(),
            })
            .collect(),
    };

    let mut content = String::new();
    content.push_str("# Podman Registry Configuration\n");
    content.push_str("# Generated by zuti\n\n");

    match toml::to_string_pretty(&config) {
        Ok(toml_str) => {
            content.push_str(&toml_str);
        }
        Err(e) => {
            log::error!("Failed to serialize config to TOML: {}", e);
        }
    }

    content
}

/// Add a mirror to existing registry (uses first available registry or docker.io)
///
/// # Endpoint
/// POST /docker/setting/mirror
#[post("/docker/setting/mirror")]
pub async fn add_registry_mirror(
    req: HttpRequest,
    pool: web::Data<DbPool>,
    body: web::Json<AddMirrorRequest>,
) -> impl Responder {
    // 1. Verify admin access
    let _admin_username = match verify_admin_access(&req, &pool).await {
        Ok(username) => username,
        Err(response) => return response,
    };

    // 2. Validate request
    let req_body = body.into_inner();
    let location = req_body.location.trim();

    if location.is_empty() {
        return HttpResponse::BadRequest().json(AddMirrorResponse {
            success: false,
            message: "Mirror location is required".to_string(),
        });
    }

    // 3. Read existing config
    let content = read_registry_config().unwrap_or_default();
    let mut groups = parse_mirror_groups(&content);

    // 4. Find registry group to add mirror to
    // Priority: docker.io > first available
    let group_index = groups.iter().position(|g| g.prefix == "docker.io")
        .or_else(|| if groups.is_empty() { None } else { Some(0) });
    
    let prefix = match group_index {
        Some(index) => {
            let prefix = groups[index].prefix.clone();
            
            // Check if mirror already exists in any registry
            for group in &groups {
                if group.mirrors.iter().any(|m| m.location == location) {
                    return HttpResponse::BadRequest().json(AddMirrorResponse {
                        success: false,
                        message: format!("Mirror '{}' already exists", location),
                    });
                }
            }
            
            // Add mirror
            groups[index].mirrors.push(MirrorEntry {
                location: location.to_string(),
                insecure: req_body.insecure,
            });
            prefix
        }
        None => {
            return HttpResponse::BadRequest().json(AddMirrorResponse {
                success: false,
                message: "No primary registry found. Please create it first using /docker/setting/registry".to_string(),
            });
        }
    };

    // 5. Backup and write config
    if let Err(e) = fs::copy(REGISTRY_CONF_PATH, REGISTRY_CONF_BACKUP_PATH) {
        return HttpResponse::InternalServerError().json(AddMirrorResponse {
            success: false,
            message: format!("Failed to backup config: {}", e),
        });
    }

    let new_content = generate_config_from_groups(&groups);
    if let Err(e) = fs::write(REGISTRY_CONF_PATH, new_content) {
        return HttpResponse::InternalServerError().json(AddMirrorResponse {
            success: false,
            message: format!("Failed to write config: {}", e),
        });
    }

    HttpResponse::Ok().json(AddMirrorResponse {
        success: true,
        message: format!("Mirror '{}' added to prefix '{}'", location, prefix),
    })
}

/// List all registry mirrors grouped by prefix
///
/// # Endpoint
/// GET /docker/setting/mirror
#[get("/docker/setting/mirror")]
pub async fn list_registry_mirrors(
    req: HttpRequest,
    pool: web::Data<DbPool>,
) -> impl Responder {
    // 1. Verify admin access
    if let Err(response) = validate_token_with_db(&req, &pool).await {
        return response;
    }

    // 2. Read config
    let content = match read_registry_config() {
        Ok(c) => c,
        Err(e) => {
            return HttpResponse::InternalServerError().json(serde_json::json!({
                "success": false,
                "message": e,
            }));
        }
    };

    let mirrors: Vec<MirrorEntry> = if content.is_empty() {
        Vec::new()
    } else {
        let groups = parse_mirror_groups(&content);
        // Only list registry mirrors (exclude primary registries)
        groups
            .into_iter()
            .flat_map(|g| g.mirrors)
            .collect()
    };

    HttpResponse::Ok().json(serde_json::json!({
        "success": true,
        "mirrors": mirrors,
    }))
}

/// Delete a mirror from registry by location (searches all registries)
///
/// # Endpoint
/// DELETE /docker/setting/mirror
#[delete("/docker/setting/mirror")]
pub async fn delete_registry_mirror_entry(
    req: HttpRequest,
    pool: web::Data<DbPool>,
    body: web::Json<AddMirrorRequest>,
) -> impl Responder {
    // 1. Verify admin access
    let _admin_username = match verify_admin_access(&req, &pool).await {
        Ok(username) => username,
        Err(response) => return response,
    };

    // 2. Validate request
    let req_body = body.into_inner();
    let location = req_body.location.trim();

    if location.is_empty() {
        return HttpResponse::BadRequest().json(MirrorListResponse {
            success: false,
            message: "Mirror location is required".to_string(),
            groups: None,
        });
    }

    // 3. Read existing config
    let content = match read_registry_config() {
        Ok(c) => c,
        Err(e) => {
            return HttpResponse::InternalServerError().json(MirrorListResponse {
                success: false,
                message: e,
                groups: None,
            });
        }
    };

    let mut groups = parse_mirror_groups(&content);
    let mut found = false;
    let mut affected_prefix = String::new();

    // 4. Search all groups and remove mirror by location
    for group in &mut groups {
        let original_len = group.mirrors.len();
        group.mirrors.retain(|m| m.location != location);
        if group.mirrors.len() < original_len {
            found = true;
            affected_prefix = group.prefix.clone();
        }
    }

    if !found {
        return HttpResponse::NotFound().json(MirrorListResponse {
            success: false,
            message: format!("Mirror '{}' not found", location),
            groups: Some(groups),
        });
    }

    // 5. Backup and write config
    if let Err(e) = fs::copy(REGISTRY_CONF_PATH, REGISTRY_CONF_BACKUP_PATH) {
        return HttpResponse::InternalServerError().json(MirrorListResponse {
            success: false,
            message: format!("Failed to backup config: {}", e),
            groups: None,
        });
    }

    let new_content = generate_config_from_groups(&groups);
    if let Err(e) = fs::write(REGISTRY_CONF_PATH, new_content) {
        return HttpResponse::InternalServerError().json(MirrorListResponse {
            success: false,
            message: format!("Failed to write config: {}", e),
            groups: None,
        });
    }

    HttpResponse::Ok().json(MirrorListResponse {
        success: true,
        message: format!("Mirror '{}' deleted from prefix '{}'", location, affected_prefix),
        groups: Some(groups),
    })
}

// ============================================================================
// Volume Setting Management (Stored in ZUTI_SETTING_FILE)
// ============================================================================

/// Volume configuration entry
#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct VolumeSetting {
    /// Volume name/identifier
    pub name: String,
    /// Host path for the volume
    pub host_path: String,
    /// Volume description/notes
    #[serde(default)]
    pub description: Option<String>,
}

/// Volume configuration wrapper for the setting file
#[derive(Deserialize, Serialize, Debug, Default)]
pub struct VolumeConfig {
    #[serde(default)]
    pub volumes: Vec<VolumeSetting>,
}

/// Set/Add volume request
#[derive(Deserialize, Debug)]
pub struct SetVolumeRequest {
    pub name: String,
    pub host_path: String,
    pub description: Option<String>,
}

/// Delete volume request
#[derive(Deserialize, Debug)]
pub struct DeleteVolumeRequest {
    pub name: String,
}

/// Volume response
#[derive(Serialize)]
pub struct VolumeResponse {
    pub success: bool,
    pub message: String,
    pub volumes: Option<Vec<VolumeSetting>>,
}

/// Read volume configuration from ZUTI_SETTING_FILE
fn read_volume_config() -> Result<VolumeConfig, String> {
    let path = Path::new(ZUTI_SETTING_FILE);
    if !path.exists() {
        return Ok(VolumeConfig::default());
    }

    let content = fs::read_to_string(path)
        .map_err(|e| format!("Failed to read volume config: {}", e))?;

    if content.trim().is_empty() {
        return Ok(VolumeConfig::default());
    }

    // Parse as JSON, if fails, try to read as TOML
    match serde_json::from_str::<VolumeConfig>(&content) {
        Ok(config) => Ok(config),
        Err(_) => {
            // Try TOML format
            toml::from_str::<VolumeConfig>(&content)
                .map_err(|e| format!("Failed to parse volume config: {}", e))
        }
    }
}

/// Check if host_path is in forbidden directory list
fn is_forbidden_path(host_path: &str) -> Option<&'static str> {
    let normalized_path = host_path.trim_end_matches('/');
    if normalized_path.is_empty() || normalized_path == "/" {
        return Some("/");
    }

    for &forbidden in FORBID_DIRECTORY {
        // Check if path is exactly the forbidden directory or is a subdirectory
        if normalized_path == forbidden || normalized_path.starts_with(&format!("{}/", forbidden)) {
            return Some(forbidden);
        }
    }
    None
}

/// Validate a volume host path: must not be inside FORBID_DIRECTORY, must exist,
/// and must be readable by the current process.
fn validate_volume_host_path(host_path: &str) -> Result<(), String> {
    let trimmed = host_path.trim();
    if trimmed.is_empty() {
        return Err("Volume host path is required".to_string());
    }

    // Check the raw path first so forbidden paths are rejected even if they
    // do not exist or cannot be canonicalized.
    if let Some(forbidden) = is_forbidden_path(trimmed) {
        return Err(format!(
            "Host path '{}' in volume is not allowed: it conflicts with forbidden directory '{}'",
            host_path, forbidden
        ));
    }

    // Canonicalize to resolve ".", ".." and symlinks before checking again,
    // so forbidden directories cannot be bypassed indirectly.
    let canonical = fs::canonicalize(trimmed).map_err(|e| {
        format!(
            "Volume host path '{}' does not exist or cannot be accessed: {}",
            host_path, e
        )
    })?;

    if let Some(forbidden) = is_forbidden_path(&canonical.to_string_lossy()) {
        return Err(format!(
            "Host path '{}' in volume is not allowed: it conflicts with forbidden directory '{}'",
            host_path, forbidden
        ));
    }

    // Verify the path is actually readable (takes real permissions / ACLs into account)
    if let Err(e) = fs::File::open(&canonical) {
        return Err(format!(
            "Volume host path '{}' is not readable: {}",
            host_path, e
        ));
    }

    Ok(())
}

/// Write volume configuration to ZUTI_SETTING_FILE
fn write_volume_config(config: &VolumeConfig) -> Result<(), String> {
    // Validate all host paths against forbidden directories
    for volume in &config.volumes {
        if let Some(forbidden) = is_forbidden_path(&volume.host_path) {
            return Err(format!(
                "Host path '{}' is not allowed: it conflicts with forbidden directory '{}'",
                volume.host_path, forbidden
            ));
        }
    }

    let path = Path::new(ZUTI_SETTING_FILE);

    // Create parent directory if not exists
    if let Some(parent) = path.parent() {
        if !parent.exists() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create config directory: {}", e))?;
        }
    }

    // Write as TOML format for better readability
    let content = toml::to_string_pretty(config)
        .map_err(|e| format!("Failed to serialize volume config: {}", e))?;

    fs::write(path, content)
        .map_err(|e| format!("Failed to write volume config: {}", e))
}

/// Set/Add volume configuration
///
/// # Endpoint
/// POST /docker/setting/volume
///
/// # Request Body
/// ```json
/// {
///     "name": "data-volume",
///     "host_path": "/data/myapp",
///     "description": "Application data volume"
/// }
/// ```
#[post("/docker/setting/volume")]
pub async fn set_volume(
    req: HttpRequest,
    pool: web::Data<DbPool>,
    body: web::Json<SetVolumeRequest>,
) -> impl Responder {
    // 1. Verify admin access
    let _admin_username = match verify_admin_access(&req, &pool).await {
        Ok(username) => username,
        Err(response) => return response,
    };

    // 2. Validate request
    let req_body = body.into_inner();
    let name = req_body.name.trim();
    let host_path = req_body.host_path.trim();

    if name.is_empty() {
        return HttpResponse::BadRequest().json(VolumeResponse {
            success: false,
            message: "Volume name is required".to_string(),
            volumes: None,
        });
    }

    if host_path.is_empty() {
        return HttpResponse::BadRequest().json(VolumeResponse {
            success: false,
            message: "Host path is required".to_string(),
            volumes: None,
        });
    }

    // 3. Read existing config
    let mut config = match read_volume_config() {
        Ok(c) => c,
        Err(e) => {
            return HttpResponse::InternalServerError().json(VolumeResponse {
                success: false,
                message: e,
                volumes: None,
            });
        }
    };

    // 4. Check if volume with same name exists, update or add
    let existing_index = config.volumes.iter().position(|v| v.name == name);

    let new_volume = VolumeSetting {
        name: name.to_string(),
        host_path: host_path.to_string(),
        description: req_body.description,
    };

    let message = if let Some(index) = existing_index {
        config.volumes[index] = new_volume;
        format!("Volume '{}' updated successfully", name)
    } else {
        config.volumes.push(new_volume);
        format!("Volume '{}' added successfully", name)
    };

    // 5. Write config
    if let Err(e) = write_volume_config(&config) {
        return HttpResponse::InternalServerError().json(VolumeResponse {
            success: false,
            message: e,
            volumes: None,
        });
    }

    HttpResponse::Ok().json(VolumeResponse {
        success: true,
        message,
        volumes: Some(config.volumes),
    })
}

/// Get all volume configurations
///
/// # Endpoint
/// GET /docker/setting/volume
#[get("/docker/setting/volume")]
pub async fn get_volumes(
    req: HttpRequest,
    pool: web::Data<DbPool>,
) -> impl Responder {
    // 1. Verify admin access
    let _admin_username = match verify_admin_access(&req, &pool).await {
        Ok(username) => username,
        Err(response) => return response,
    };

    // 2. Read config
    match read_volume_config() {
        Ok(config) => {
            let count = config.volumes.len();
            HttpResponse::Ok().json(VolumeResponse {
                success: true,
                message: format!("Found {} volume(s)", count),
                volumes: Some(config.volumes),
            })
        }
        Err(e) => HttpResponse::InternalServerError().json(VolumeResponse {
            success: false,
            message: e,
            volumes: None,
        }),
    }
}

/// Delete volume configuration
///
/// # Endpoint
/// DELETE /docker/setting/volume/{name}
///
/// # Path Parameters
/// - `name`: Volume name to delete
#[delete("/docker/setting/volume/{name}")]
pub async fn delete_volume(
    req: HttpRequest,
    pool: web::Data<DbPool>,
    path: web::Path<String>,
) -> impl Responder {
    // 1. Verify admin access
    let _admin_username = match verify_admin_access(&req, &pool).await {
        Ok(username) => username,
        Err(response) => return response,
    };

    // 2. Get volume name
    let name = path.into_inner().trim().to_string();

    if name.is_empty() {
        return HttpResponse::BadRequest().json(VolumeResponse {
            success: false,
            message: "Volume name is required".to_string(),
            volumes: None,
        });
    }

    // 3. Read existing config
    let mut config = match read_volume_config() {
        Ok(c) => c,
        Err(e) => {
            return HttpResponse::InternalServerError().json(VolumeResponse {
                success: false,
                message: e,
                volumes: None,
            });
        }
    };

    // 4. Find and remove volume
    let original_len = config.volumes.len();
    config.volumes.retain(|v| v.name != name);

    if config.volumes.len() == original_len {
        return HttpResponse::NotFound().json(VolumeResponse {
            success: false,
            message: format!("Volume '{}' not found", name),
            volumes: None,
        });
    }

    // 5. Write config
    if let Err(e) = write_volume_config(&config) {
        return HttpResponse::InternalServerError().json(VolumeResponse {
            success: false,
            message: e,
            volumes: None,
        });
    }

    HttpResponse::Ok().json(VolumeResponse {
        success: true,
        message: format!("Volume '{}' deleted successfully", name),
        volumes: Some(config.volumes),
    })
}

// ============================================================================
// Container Log Operations
// ============================================================================

/// Container log query parameters
#[derive(Deserialize, Debug)]
pub struct ContainerLogQuery {
    /// Page number (1-based)
    #[serde(default = "default_log_page")]
    pub page: usize,
    /// Lines per page
    #[serde(default = "default_log_page_size")]
    pub page_size: usize,
    /// If provided, only return last N lines (overrides pagination)
    #[serde(default)]
    pub tail: Option<usize>,
}

fn default_log_page() -> usize {
    1
}

fn default_log_page_size() -> usize {
    100
}

/// Container log response
#[derive(Serialize)]
pub struct ContainerLogResponse {
    pub success: bool,
    pub message: String,
    pub container_id: String,
    pub logs: Vec<String>,
    pub total_lines: usize,
    pub page: usize,
    pub page_size: usize,
    pub total_pages: usize,
}

/// Get container logs via podman logs with pagination
///
/// # Endpoint
/// GET /docker/log/{container_id}
///
/// # Query Parameters
/// - `page`: Page number (1-based, default: 1)
/// - `page_size`: Lines per page (default: 100)
/// - `tail`: If provided, return only the last N lines (ignores page/page_size)
///
/// # Response
/// ```json
/// {
///     "success": true,
///     "message": "Retrieved 50 lines, showing page 1",
///     "container_id": "8374cd91f06e",
///     "logs": ["line1", "line2"],
///     "total_lines": 50,
///     "page": 1,
///     "page_size": 100,
///     "total_pages": 1
/// }
/// ```
#[get("/docker/log/{container_id}")]
pub async fn docker_container_log(
    req: HttpRequest,
    pool: web::Data<DbPool>,
    path: web::Path<String>,
    query: web::Query<ContainerLogQuery>,
) -> impl Responder {
    // 1. Verify access
    if let Err(response) = validate_token_with_db(&req, &pool).await {
        return response;
    }

    let container_id = path.into_inner().trim().to_string();
    if container_id.is_empty() {
        return HttpResponse::BadRequest().json(ContainerLogResponse {
            success: false,
            message: "Container ID is required".to_string(),
            container_id: String::new(),
            logs: vec![],
            total_lines: 0,
            page: 1,
            page_size: query.page_size,
            total_pages: 0,
        });
    }

    // 2. Build podman logs command
    let mut cmd = Command::new("podman");
    cmd.arg("logs");

    if let Some(tail) = query.tail {
        cmd.arg("--tail").arg(tail.to_string());
    }

    cmd.arg(&container_id);

    let output = match cmd.output() {
        Ok(output) => output,
        Err(e) => {
            return HttpResponse::InternalServerError().json(ContainerLogResponse {
                success: false,
                message: format!("Failed to execute podman logs: {}", e),
                container_id,
                logs: vec![],
                total_lines: 0,
                page: 1,
                page_size: query.page_size,
                total_pages: 0,
            });
        }
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return HttpResponse::InternalServerError().json(ContainerLogResponse {
            success: false,
            message: format!("podman logs failed: {}", stderr),
            container_id,
            logs: vec![],
            total_lines: 0,
            page: 1,
            page_size: query.page_size,
            total_pages: 0,
        });
    }

    // 3. Parse logs (merge stdout and stderr, as container logs may go to either)
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    let mut all_lines: Vec<String> = stdout.lines().map(|s| s.to_string()).collect();
    if all_lines.is_empty() && !stderr.is_empty() {
        // If stdout is empty but stderr has content, use stderr
        // (many containers write logs to stderr)
        all_lines = stderr.lines().map(|s| s.to_string()).collect();
    } else if !stderr.is_empty() {
        // If both have content, append stderr lines after stdout lines
        for line in stderr.lines() {
            all_lines.push(line.to_string());
        }
    }

    let total_lines = all_lines.len();

    // 4. Pagination
    let page_size = query.page_size.max(1);
    let page = query.page.max(1);
    let total_pages = if total_lines == 0 {
        1
    } else {
        ((total_lines + page_size - 1) / page_size).max(1)
    };

    let logs = if let Some(tail) = query.tail {
        // tail mode: return all fetched lines
        all_lines
    } else {
        let start = (page - 1) * page_size;
        if start >= total_lines {
            vec![]
        } else {
            let end = (start + page_size).min(total_lines);
            all_lines[start..end].to_vec()
        }
    };

    let current_page = if query.tail.is_some() { 1 } else { page };
    let current_total_pages = if query.tail.is_some() { 1 } else { total_pages };

    HttpResponse::Ok().json(ContainerLogResponse {
        success: true,
        message: format!(
            "Retrieved {} lines, showing page {} of {}",
            total_lines, current_page, current_total_pages
        ),
        container_id,
        logs,
        total_lines,
        page: current_page,
        page_size: query.page_size,
        total_pages: current_total_pages,
    })
}

// ============================================================================
// Container Lifecycle Operations
// ============================================================================

/// Container operation request
#[derive(Deserialize, Debug)]
pub struct ContainerOperationRequest {
    pub container_id: String,
}

/// Container operation response
#[derive(Serialize)]
pub struct ContainerOperationResponse {
    pub success: bool,
    pub message: String,
}

/// Start a container by ID or name
///
/// # Endpoint
/// POST /docker/start
///
/// # Request Body
/// { "container_id": "abc123..." }
#[post("/docker/start")]
pub async fn docker_start_container(
    req: HttpRequest,
    pool: web::Data<DbPool>,
    body: web::Json<ContainerOperationRequest>,
) -> impl Responder {
    let _admin_username = match verify_admin_access(&req, &pool).await {
        Ok(username) => username,
        Err(response) => return response,
    };

    let container_id = body.container_id.trim();
    if container_id.is_empty() {
        return HttpResponse::BadRequest().json(ContainerOperationResponse {
            success: false,
            message: "Container ID or name is required".to_string(),
        });
    }

    let docker = match Docker::connect_with_local_defaults() {
        Ok(d) => d,
        Err(e) => {
            return HttpResponse::InternalServerError().json(ContainerOperationResponse {
                success: false,
                message: format!("Failed to connect to Docker: {}", e),
            });
        }
    };

    match docker.start_container(container_id, None).await {
        Ok(_) => HttpResponse::Ok().json(ContainerOperationResponse {
            success: true,
            message: format!("Container '{}' started successfully", container_id),
        }),
        Err(e) => HttpResponse::InternalServerError().json(ContainerOperationResponse {
            success: false,
            message: format!("Failed to start container: {}", e),
        }),
    }
}

/// Stop container request
#[derive(Deserialize, Debug)]
pub struct StopContainerRequest {
    pub container_id: String,
    #[serde(default = "default_docker_stop_timeout")]
    pub timeout: i32,
}

fn default_docker_stop_timeout() -> i32 {
    10
}

/// Stop a container by ID or name
///
/// # Endpoint
/// POST /docker/stop
///
/// # Request Body
/// { "container_id": "abc123...", "timeout": 10 }
#[post("/docker/stop")]
pub async fn docker_stop_container(
    req: HttpRequest,
    pool: web::Data<DbPool>,
    body: web::Json<StopContainerRequest>,
) -> impl Responder {
    let _admin_username = match verify_admin_access(&req, &pool).await {
        Ok(username) => username,
        Err(response) => return response,
    };

    let container_id = body.container_id.trim();
    if container_id.is_empty() {
        return HttpResponse::BadRequest().json(ContainerOperationResponse {
            success: false,
            message: "Container ID or name is required".to_string(),
        });
    }

    let docker = match Docker::connect_with_local_defaults() {
        Ok(d) => d,
        Err(e) => {
            return HttpResponse::InternalServerError().json(ContainerOperationResponse {
                success: false,
                message: format!("Failed to connect to Docker: {}", e),
            });
        }
    };

    let options = bollard::query_parameters::StopContainerOptions {
        t: Some(body.timeout),
        ..Default::default()
    };

    match docker.stop_container(container_id, Some(options)).await {
        Ok(_) => HttpResponse::Ok().json(ContainerOperationResponse {
            success: true,
            message: format!("Container '{}' stopped successfully", container_id),
        }),
        Err(e) => HttpResponse::InternalServerError().json(ContainerOperationResponse {
            success: false,
            message: format!("Failed to stop container: {}", e),
        }),
    }
}

/// Restart container request
#[derive(Deserialize, Debug)]
pub struct RestartContainerRequest {
    pub container_id: String,
    #[serde(default = "default_docker_restart_timeout")]
    pub timeout: i32,
}

fn default_docker_restart_timeout() -> i32 {
    10
}

/// Restart a container by ID or name
///
/// # Endpoint
/// POST /docker/restart
///
/// # Request Body
/// { "container_id": "abc123...", "timeout": 10 }
#[post("/docker/restart")]
pub async fn docker_restart_container(
    req: HttpRequest,
    pool: web::Data<DbPool>,
    body: web::Json<RestartContainerRequest>,
) -> impl Responder {
    let _admin_username = match verify_admin_access(&req, &pool).await {
        Ok(username) => username,
        Err(response) => return response,
    };

    let container_id = body.container_id.trim();
    if container_id.is_empty() {
        return HttpResponse::BadRequest().json(ContainerOperationResponse {
            success: false,
            message: "Container ID or name is required".to_string(),
        });
    }

    let docker = match Docker::connect_with_local_defaults() {
        Ok(d) => d,
        Err(e) => {
            return HttpResponse::InternalServerError().json(ContainerOperationResponse {
                success: false,
                message: format!("Failed to connect to Docker: {}", e),
            });
        }
    };

    let options = bollard::query_parameters::RestartContainerOptions {
        t: Some(body.timeout),
        ..Default::default()
    };

    match docker.restart_container(container_id, Some(options)).await {
        Ok(_) => HttpResponse::Ok().json(ContainerOperationResponse {
            success: true,
            message: format!("Container '{}' restarted successfully", container_id),
        }),
        Err(e) => HttpResponse::InternalServerError().json(ContainerOperationResponse {
            success: false,
            message: format!("Failed to restart container: {}", e),
        }),
    }
}

/// Remove a container by ID or name
///
/// # Endpoint
/// POST /docker/remove
///
/// # Request Body
/// { "container_id": "abc123..." }
#[post("/docker/remove")]
pub async fn docker_remove_container(
    req: HttpRequest,
    pool: web::Data<DbPool>,
    body: web::Json<ContainerOperationRequest>,
) -> impl Responder {
    let _admin_username = match verify_admin_access(&req, &pool).await {
        Ok(username) => username,
        Err(response) => return response,
    };

    let container_id = body.container_id.trim();
    if container_id.is_empty() {
        return HttpResponse::BadRequest().json(ContainerOperationResponse {
            success: false,
            message: "Container ID or name is required".to_string(),
        });
    }

    let docker = match Docker::connect_with_local_defaults() {
        Ok(d) => d,
        Err(e) => {
            return HttpResponse::InternalServerError().json(ContainerOperationResponse {
                success: false,
                message: format!("Failed to connect to Docker: {}", e),
            });
        }
    };

    let options = bollard::query_parameters::RemoveContainerOptions {
        force: true,
        v: true,
        ..Default::default()
    };

    match docker.remove_container(container_id, Some(options)).await {
        Ok(_) => HttpResponse::Ok().json(ContainerOperationResponse {
            success: true,
            message: format!("Container '{}' removed successfully", container_id),
        }),
        Err(e) => HttpResponse::InternalServerError().json(ContainerOperationResponse {
            success: false,
            message: format!("Failed to remove container: {}", e),
        }),
    }
}

// ============================================================================
// Container Note (JSON Config File) Management
// ============================================================================

/// Container note entry
#[derive(Serialize, Debug)]
pub struct ContainerNote {
    pub id: String,
    pub content: serde_json::Value,
}

/// List container notes response
#[derive(Serialize)]
pub struct ListContainerNotesResponse {
    pub success: bool,
    pub message: String,
    pub notes: Vec<String>,
}

/// Single container note response
#[derive(Serialize)]
pub struct ContainerNoteResponse {
    pub success: bool,
    pub message: String,
    pub note: Option<ContainerNote>,
}

/// Delete container note response
#[derive(Serialize)]
pub struct DeleteContainerNoteResponse {
    pub success: bool,
    pub message: String,
}

/// List all container JSON config files
///
/// # Endpoint
/// GET /docker/note
#[get("/docker/note")]
pub async fn list_container_notes(
    req: HttpRequest,
    pool: web::Data<DbPool>,
) -> impl Responder {
    if let Err(response) = validate_token_with_db(&req, &pool).await {
        return response;
    }

    let config_dir = Path::new(PODMAN_CONTAINER_CONFIG_PATH);
    if !config_dir.exists() {
        return HttpResponse::Ok().json(ListContainerNotesResponse {
            success: true,
            message: "Config directory does not exist".to_string(),
            notes: vec![],
        });
    }

    let mut notes = Vec::new();
    match fs::read_dir(config_dir) {
        Ok(entries) => {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file() {
                    if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                        notes.push(name.to_string());
                    }
                }
            }
        }
        Err(e) => {
            return HttpResponse::InternalServerError().json(ListContainerNotesResponse {
                success: false,
                message: format!("Failed to read config directory: {}", e),
                notes: vec![],
            });
        }
    }

    // Filenames start with a Unix timestamp in seconds, so reverse lexicographical
    // order puts the most recently created notes first.
    notes.sort_by(|a, b| b.cmp(a));

    HttpResponse::Ok().json(ListContainerNotesResponse {
        success: true,
        message: format!("Found {} note(s)", notes.len()),
        notes,
    })
}

/// Get a single container JSON config file
///
/// # Endpoint
/// GET /docker/note/{id}
#[get("/docker/note/{id}")]
pub async fn get_container_note(
    req: HttpRequest,
    pool: web::Data<DbPool>,
    path: web::Path<String>,
) -> impl Responder {
    if let Err(response) = validate_token_with_db(&req, &pool).await {
        return response;
    }

    let id = path.into_inner().trim().to_string();
    if id.is_empty() {
        return HttpResponse::BadRequest().json(ContainerNoteResponse {
            success: false,
            message: "Note ID is required".to_string(),
            note: None,
        });
    }

    let config_path = Path::new(PODMAN_CONTAINER_CONFIG_PATH).join(format!("{}", id));
    if !config_path.exists() {
        return HttpResponse::NotFound().json(ContainerNoteResponse {
            success: false,
            message: format!("Note '{}' not found", id),
            note: None,
        });
    }

    let content = match fs::read_to_string(&config_path) {
        Ok(data) => match serde_json::from_str(&data) {
            Ok(val) => val,
            Err(e) => {
                return HttpResponse::InternalServerError().json(ContainerNoteResponse {
                    success: false,
                    message: format!("Failed to parse note JSON: {}", e),
                    note: None,
                });
            }
        },
        Err(e) => {
            return HttpResponse::InternalServerError().json(ContainerNoteResponse {
                success: false,
                message: format!("Failed to read note file: {}", e),
                note: None,
            });
        }
    };

    HttpResponse::Ok().json(ContainerNoteResponse {
        success: true,
        message: format!("Note '{}' retrieved successfully", id),
        note: Some(ContainerNote { id, content }),
    })
}

/// Delete a container JSON config file
///
/// # Endpoint
/// DELETE /docker/note/{id}
#[delete("/docker/note/{id}")]
pub async fn delete_container_note(
    req: HttpRequest,
    pool: web::Data<DbPool>,
    path: web::Path<String>,
) -> impl Responder {
    let _admin_username = match verify_admin_access(&req, &pool).await {
        Ok(username) => username,
        Err(response) => return response,
    };

    let id = path.into_inner().trim().to_string();
    if id.is_empty() {
        return HttpResponse::BadRequest().json(DeleteContainerNoteResponse {
            success: false,
            message: "Note ID is required".to_string(),
        });
    }

    let config_path = Path::new(PODMAN_CONTAINER_CONFIG_PATH).join(format!("{}", id));
    if !config_path.exists() {
        return HttpResponse::NotFound().json(DeleteContainerNoteResponse {
            success: false,
            message: format!("Note '{}' not found", id),
        });
    }

    match fs::remove_file(&config_path) {
        Ok(_) => HttpResponse::Ok().json(DeleteContainerNoteResponse {
            success: true,
            message: format!("Note '{}' deleted successfully", id),
        }),
        Err(e) => HttpResponse::InternalServerError().json(DeleteContainerNoteResponse {
            success: false,
            message: format!("Failed to delete note '{}': {}", id, e),
        }),
    }
}
