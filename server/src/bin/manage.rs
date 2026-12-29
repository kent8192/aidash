use aidash_server::bootstrap::{Build, management};

fn main() {
	management::main(&Build::COMMUNITY, false);
}
