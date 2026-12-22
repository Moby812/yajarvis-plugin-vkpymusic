use jarvis_plugin_sdk::process;
use vkpymusic::plugin::VkPlugin;

fn start(
    init: process::Init,
    _host: process::HostLink,
) -> Result<Box<dyn jarvis_plugin_sdk::Plugin>, String> {
    Ok(Box::new(VkPlugin::new(&init.settings)))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::io::Result<()> {
    process::serve_rpc(start).await
}
