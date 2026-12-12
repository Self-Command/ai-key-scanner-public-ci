mod config;

fn main() {
    let settings = config::Settings::from_env();
    println!("{} listening on {}", settings.service_name, settings.bind_address);
}
