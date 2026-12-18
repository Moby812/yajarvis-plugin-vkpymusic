use jarvis_plugin_sdk::process;
use vkpymusic::plugin::VkPlugin;

fn start(init: process::Init) -> Result<Box<dyn jarvis_plugin_sdk::Plugin>, String> {
    Ok(Box::new(VkPlugin::new(&init.settings)))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::io::Result<()> {
    process::serve(start).await
}
