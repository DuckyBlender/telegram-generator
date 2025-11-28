# Telegram Image Generator Bot

This is a Telegram bot that generates images using ComfyUI.

## Setup

1. Install dependencies: `cargo build`

2. Set environment variables in `.env`:
   - `TELEGRAM_BOT_TOKEN`: Your Telegram bot token
   - `COMFYUI_URL`: URL of your ComfyUI instance (default: http://localhost:8188)

3. Run the bot: `cargo run`

## Usage

Send `/image <prompt>` to generate an image. Aliases: `/img`, `/zimage`, `/zimg`.

You can also reply to a message with the command to use that message's text as the prompt.