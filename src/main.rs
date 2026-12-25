use jarvis_plugin_sdk::process;
use vkpymusic::bridge::HostBridge;
use vkpymusic::plugin::VkPlugin;

fn start(
    init: process::Init,
    host: process::HostLink,
) -> Result<Box<dyn jarvis_plugin_sdk::Plugin>, String> {
    let bridge = HostBridge::from_sdk(host, tokio::runtime::Handle::current());
    Ok(Box::new(VkPlugin::with_bridge(&init.settings, Some(bridge))))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::io::Result<()> {
    process::serve_rpc(start).await
}
