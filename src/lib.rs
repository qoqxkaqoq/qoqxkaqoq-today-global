use agent2api_wasm_sdk::{self as sdk, Result, Value};
use agent2api_wasm_today_core::{handle as dispatch, Region};

sdk::export_provider!(handle);

fn handle(method: &str, params: Value) -> Result<Value> {
    dispatch(Region::Global, method, params)
}
