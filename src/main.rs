use jarvis_plugin_sdk::process;
use vkpymusic::plugin::VkPlugin;

fn start(init: process::Init) -> Result<Box<dyn jarvis_plugin_sdk::Plugin>, String> {
    let plugin = VkPlugin::new(&init.settings);
    plugin.start_talk_watcher();
    Ok(Box::new(plugin))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::io::Result<()> {
    process::serve(start).await
}
