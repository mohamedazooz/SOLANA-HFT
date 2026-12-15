import unittest

from check_layer_boundaries import imported_crate_roots


class ImportedCrateRootsTests(unittest.TestCase):
    def test_detects_simple_and_aliased_imports(self):
        source = """
use solana_client::rpc_client::RpcClient;
pub use reqwest as http;
extern crate tokio_tungstenite;
"""
        self.assertEqual(
            imported_crate_roots(source),
            {"solana_client", "reqwest", "tokio_tungstenite"},
        )

    def test_detects_multiline_group_import(self):
        source = """
use {
    crate::local::Thing,
    yellowstone_grpc_proto::geyser::SubscribeRequest,
};
"""
        self.assertIn("yellowstone_grpc_proto", imported_crate_roots(source))

    def test_ignores_comments_and_type_references(self):
        source = '''
// use solana_client::RpcClient;
/*
use reqwest::Client;
*/
struct Transport {
    client: solana_client::rpc_client::RpcClient,
}
const NOTE: &str = "use tokio_tungstenite::connect";
'''
        self.assertEqual(imported_crate_roots(source), set())

    def test_detects_import_nested_in_crate_group(self):
        source = "use crate::{state::Snapshot, arb_provider::RpcFetcher};"
        self.assertIn("arb_provider", imported_crate_roots(source))

    def test_nested_block_comments_do_not_expose_imports(self):
        source = """
/*
    outer comment
    /*
        use reqwest::Client;
    */
    still commented
*/
use solana_client::rpc_client::RpcClient;
"""
        self.assertEqual(imported_crate_roots(source), {"solana_client"})

    def test_comment_markers_inside_regular_and_raw_strings_are_not_comments(self):
        source = r'''
const REGULAR: &str = "/* use reqwest::Client; */";
const RAW: &str = r###"
    // use solana_client::RpcClient;
    /* use reqwest::Client; */
"###;
use arb_provider::RpcFetcher;
'''
        self.assertEqual(imported_crate_roots(source), {"arb_provider"})

    def test_test_only_inline_module_is_not_scanned_as_production(self):
        source = """
#[cfg(test)]
mod tests {
    use reqwest::Client;
    fn nested() {
        let _ = "}";
    }
}
use arb_provider::RpcFetcher;
"""
        self.assertEqual(imported_crate_roots(source), {"arb_provider"})

    def test_production_import_after_test_module_is_still_detected(self):
        source = """
#[cfg(test)]
mod tests {
    use reqwest::Client;
}
pub use solana_client::rpc_client::RpcClient;
"""
        self.assertEqual(imported_crate_roots(source), {"solana_client"})


if __name__ == "__main__":
    unittest.main()
