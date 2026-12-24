import unittest

from check_reqwest_tls import check_tree


TREE = """0|yagna v0.18.2|
1|ya-erc20-driver v0.4.0|
2|reqwest v0.12.28|rustls-tls-webpki-roots,stream
1|ya-net v0.3.0|iroh
2|iroh v1.7.0|tls-ring
3|iroh-relay v1.7.0|tls-ring
4|reqwest v0.13.5|rustls-no-provider,stream
3|reqwest v0.13.5|rustls-no-provider,stream (*)
"""


class ProductionTls(unittest.TestCase):
    def test_iroh_and_workspace_clients(self):
        check_tree(TREE)

    def test_rejects_unreviewed_consumers_and_root_changes(self):
        for tree in (
            TREE + "1|reqwest v0.13.5|rustls-no-provider,stream (*)",
            TREE.replace("rustls-tls-webpki-roots", "rustls-tls-native-roots"),
            TREE.replace("rustls-no-provider", "default-tls"),
            TREE.replace("tls-ring", "tls-ring,platform-verifier"),
            TREE.replace("iroh-relay v1.7.0", "iroh-relay v1.8.0"),
            TREE.replace("stream", "stream,native-tls"),
            "0|yagna v0.18.2|",
        ):
            with self.subTest(tree=tree), self.assertRaises(SystemExit):
                check_tree(tree)


if __name__ == "__main__":
    unittest.main()
