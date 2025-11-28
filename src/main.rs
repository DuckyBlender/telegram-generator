use comfyui_client::{
    ClientBuilder,
    meta::{ComfyEvent, Event},
};
use dotenvy::dotenv;
use futures_util::StreamExt;
use log::{debug, error, info};
use reqwest;
use rand::Rng;
use serde_json::{json, Value};
use std::env;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use teloxide::{
    prelude::*,
    sugar::request::RequestReplyExt,
    types::{ChatAction, InputFile, ParseMode},
    utils::command::BotCommands,
};

const STEPS: u32 = 8;
const WIDTH: u32 = 1024;
const HEIGHT: u32 = 1024;
const ETA_SECONDS_PER_IMAGE: u32 = 12;

fn setup_logging() -> Result<(), fern::InitError> {
    let log_file = fern::log_file("telegram-generator.log")?;
    
    fern::Dispatch::new()
        .format(|out, message, record| {
            out.finish(format_args!(
                "[{} {} {}] {}",
                chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
                record.level(),
                record.target(),
                message
            ))
        })
        .level(log::LevelFilter::Debug)
        .chain(std::io::stdout())
        .chain(log_file)
        .apply()?;
    Ok(())
}

fn load_workflow() -> Value {
    let workflow_str = include_str!("../workflows/image_z_image_turbo_api.json");
    serde_json::from_str(workflow_str).expect("Failed to parse workflow JSON")
}

async fn get_queue_size(comfyui_url: &str) -> u32 {
    let url = format!("{}/queue", comfyui_url);
    if let Ok(resp) = reqwest::get(&url).await {
        if let Ok(json) = resp.json::<Value>().await {
            // queue_running is array of currently running items
            // queue_pending is array of pending items
            let running = json["queue_running"].as_array().map(|a| a.len()).unwrap_or(0);
            let pending = json["queue_pending"].as_array().map(|a| a.len()).unwrap_or(0);
            return (running + pending) as u32;
        }
    }
    0
}

fn modify_workflow(workflow: &Value, prompt: &str) -> String {
    let mut workflow = workflow.clone();
    
    // Update prompt text in node 34:27
    if let Some(node) = workflow.get_mut("34:27")
        && let Some(inputs) = node.get_mut("inputs") {
            inputs["text"] = json!(prompt);
        }
    
    // Update steps in KSampler node 34:3
    if let Some(node) = workflow.get_mut("34:3")
        && let Some(inputs) = node.get_mut("inputs") {
            inputs["steps"] = json!(STEPS);
            // Generate random seed
            let seed: u64 = rand::rng().random_range(0..u64::MAX);
            inputs["seed"] = json!(seed);
        }
    
    // Update dimensions in EmptySD3LatentImage node 34:13
    if let Some(node) = workflow.get_mut("34:13")
        && let Some(inputs) = node.get_mut("inputs") {
            inputs["width"] = json!(WIDTH);
            inputs["height"] = json!(HEIGHT);
        }
    
    serde_json::to_string(&workflow).expect("Failed to serialize workflow")
}

async fn generate_image(
    comfyui_url: &str,
    workflow: &Value,
    prompt: &str,
) -> Result<Vec<u8>, String> {
    let modified_workflow = modify_workflow(workflow, prompt);
    
    let (client, mut stream) = ClientBuilder::new(comfyui_url)
        .build()
        .await
        .map_err(|e| format!("Failed to connect to ComfyUI: {}", e))?;
    
    debug!("Queueing prompt for generation");
    
    let prompt_result = client
        .post_prompt(&modified_workflow)
        .await
        .map_err(|e| format!("Failed to queue prompt: {}", e))?;
    
    info!("Queued prompt with ID: {}", prompt_result.prompt_id);
    
    while let Some(ev) = stream.next().await {
        let ev = ev.map_err(|e| format!("Stream error: {}", e))?;
        
        match ev {
            Event::Comfy(comfy_event) => match comfy_event {
                ComfyEvent::Status { .. } => {}
                ComfyEvent::ExecutionStart { .. } => {}
                ComfyEvent::ExecutionCached { .. } => {}
                ComfyEvent::Progress { data } => {
                    info!("Progress: {}/{}", data.value, data.max);
                }
                ComfyEvent::Executing { .. } => {}
                ComfyEvent::Executed { data } => {
                    debug!("Executed: {:?}", data);
                    
                    if let Some(output) = &data.output
                        && let Some(images) = &output.images
                            && let Some(image) = images.first() {
                                let buf = client
                                    .get_view(image)
                                    .await
                                    .map_err(|e| format!("Failed to get image: {}", e))?;
                                info!("Image generated successfully: {}", image.filename);
                                return Ok(buf.to_vec());
                            }
                }
                ComfyEvent::ExecutionSuccess { data } => {
                    debug!("Execution success: {:?}", data);
                    break;
                }
                ComfyEvent::ExecutionError { data } => {
                    error!("Execution error: {:?}", data);
                    return Err(format!("Execution error: {:?}", data));
                }
                ComfyEvent::ExecutionInterrupted { data } => {
                    error!("Execution interrupted: {:?}", data);
                    return Err(format!("Execution interrupted: {:?}", data));
                }
                ComfyEvent::Unknown(_) => {}
            },
            Event::Connection(_) => {}
            _ => {}
        }
    }
    
    Err("No image was generated".to_string())
}

#[derive(BotCommands, Clone)]
#[command(rename_rule = "lowercase", description = "Available commands:")]
enum Command {
    #[command(description = "display this help message")]
    Help,
    #[command(description = "generate an image. Usage: /generate <prompt> (or reply to a message)")]
    Generate(String),
    #[command(description = "start the bot")]
    Start,
}

async fn handle_command(
    bot: Bot,
    msg: Message,
    cmd: Command,
    workflow: Arc<Value>,
    comfyui_url: Arc<String>,
) -> ResponseResult<()> {
    match cmd {
        Command::Help => {
            bot.send_message(msg.chat.id, Command::descriptions().to_string())
                .reply_to(msg.id)
                .await?;
        }
        Command::Start => {
            bot.send_message(
                msg.chat.id,
                "Welcome! Use /generate <prompt> to create images.\n\
                 You can also reply to a message with /generate to use that text as the prompt.",
            )
            .reply_to(msg.id)
            .await?;
        }
        Command::Generate(args) => {
            let prompt = args.trim().to_string();
            
            // If prompt is empty, try to get it from the replied message
            let prompt = if prompt.is_empty() {
                if let Some(reply) = msg.reply_to_message() {
                    // Try to get text first, then caption
                    reply.text()
                        .or_else(|| reply.caption())
                        .map(|s| s.to_string())
                        .unwrap_or_default()
                } else {
                    String::new()
                }
            } else {
                prompt
            };
            
            if prompt.is_empty() {
                bot.send_message(msg.chat.id, "Please provide a prompt or reply to a message with /generate")
                    .reply_to(msg.id)
                    .await?;
                return Ok(());
            }
            
            info!(
                "Generating image for user {} with prompt: '{}'",
                msg.chat.id, prompt
            );
            
            // Get current queue size
            let queue_size = get_queue_size(&comfyui_url).await;
            let eta_seconds = (queue_size + 1) * ETA_SECONDS_PER_IMAGE;
            
            let queue_info = if queue_size > 0 {
                format!("Queue: {} | ETA: ~{}s", queue_size + 1, eta_seconds)
            } else {
                format!("ETA: ~{}s", eta_seconds)
            };
            
            let generating_msg = bot.send_message(
                msg.chat.id,
                format!("Generating <code>{}</code>\n{}", prompt, queue_info),
            )
            .parse_mode(ParseMode::Html)
            .reply_to(msg.id)
            .await?;
            
            // Start typing indicator loop in background
            let typing_active = Arc::new(AtomicBool::new(true));
            let typing_active_clone = typing_active.clone();
            let bot_clone = bot.clone();
            let chat_id = msg.chat.id;
            
            let typing_handle = tokio::spawn(async move {
                while typing_active_clone.load(Ordering::Relaxed) {
                    let _ = bot_clone.send_chat_action(chat_id, ChatAction::UploadPhoto).await;
                    tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;
                }
            });
            
            let result = generate_image(&comfyui_url, &workflow, &prompt).await;
            
            // Stop typing indicator
            typing_active.store(false, Ordering::Relaxed);
            typing_handle.abort();
            
            // Send one final "uploading photo" status before sending the image
            let _ = bot.send_chat_action(msg.chat.id, ChatAction::UploadPhoto).await;
            
            // Delete the "Generating" message
            let _ = bot.delete_message(msg.chat.id, generating_msg.id).await;
            
            match result {
                Ok(image_data) => {
                    bot.send_photo(msg.chat.id, InputFile::memory(image_data).file_name("generated.png"))
                        .caption(prompt)
                        .parse_mode(ParseMode::Html)
                        .reply_to(msg.id)
                        .await?;
                }
                Err(e) => {
                    error!("Failed to generate image: {}", e);
                    bot.send_message(msg.chat.id, format!("Failed to generate image: {}", e))
                        .reply_to(msg.id)
                        .await?;
                }
            }
        }
    }
    Ok(())
}

#[tokio::main]
async fn main() {
    // Load .env file
    dotenv().ok();
    
    // Setup logging
    setup_logging().expect("Failed to initialize logging");
    
    info!("Starting Telegram Image Generator Bot");
    
    let bot_token = env::var("TELEGRAM_BOT_TOKEN")
        .expect("TELEGRAM_BOT_TOKEN must be set in .env file");
    
    let comfyui_url = env::var("COMFYUI_URL")
        .unwrap_or_else(|_| "http://localhost:8188".to_string());
    
    info!("ComfyUI URL: {}", comfyui_url);
    
    let workflow = Arc::new(load_workflow());
    let comfyui_url = Arc::new(comfyui_url);
    
    let bot = Bot::new(bot_token);
    
    // Register bot commands
    bot.set_my_commands(Command::bot_commands())
        .await
        .expect("Failed to set bot commands");
    
    info!("Bot commands registered");
    
    let handler = Update::filter_message()
        .filter_command::<Command>()
        .endpoint({
            let workflow = workflow.clone();
            let comfyui_url = comfyui_url.clone();
            move |bot: Bot, msg: Message, cmd: Command| {
                let workflow = workflow.clone();
                let comfyui_url = comfyui_url.clone();
                async move { handle_command(bot, msg, cmd, workflow, comfyui_url).await }
            }
        });
    
    info!("Bot is running...");
    
    Dispatcher::builder(bot, handler)
        // Use update ID as distribution key so all updates are handled concurrently
        .default_handler(|_| async {})
        .distribution_function(|_| None::<std::convert::Infallible>)
        .enable_ctrlc_handler()
        .build()
        .dispatch()
        .await;
}
