extern crate alloc;

// Allow the placement logic to run on a host without the ESP32 CSV database.
#[allow(dead_code)]
mod csvdb {
    pub trait CsvDbId {
        fn id(&self) -> &String;
    }
}

#[allow(dead_code)]
#[path = "../src/spools_storage.rs"]
mod spools_storage;
