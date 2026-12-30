import copy
import unittest

from rig_routes import check


class RouteTests(unittest.TestCase):
    def setUp(self):
        self.models = {"models": [{"slug": "vision"}, {"slug": "writer"}]}
        self.routes = {"ocr": "reader@1=vision", "conductor": "reader@1=vision",
                       "skill": "author@2=writer"}
        self.rows = [
            dict(tenant="acme", node="bench", entry_id=name, entry_version=version, enabled=True)
            for name, version in [("reader", "1"), ("author", "2"), ("aidash.shell", "1.1.0"),
                                  ("aidash.shell_poll", "1.0.0"), ("aidash.shell_cancel", "1.0.0")]
        ]

    def verify(self):
        check(self.models, self.rows, "acme", "bench", self.routes)

    def test_incomplete_catalog_is_never_expanded(self):
        self.verify()
        for index, item in enumerate(self.rows):
            for change in [dict(enabled=False), dict(node="other"), dict(tenant="other"),
                           dict(entry_version="0"), dict(restriction={"subjects": ["other"]})]:
                with self.subTest(index=index, change=change):
                    self.rows[index] = dict(item, **change)
                    before = copy.deepcopy(self.rows)
                    with self.assertRaisesRegex(ValueError, item["entry_id"]):
                        self.verify()
                    self.assertEqual(self.rows, before)
                    self.rows[index] = item

    def test_unavailable_models_block_their_roles(self):
        self.models["models"].pop()
        with self.assertRaisesRegex(ValueError, "skill"):
            self.verify()
        self.models["models"].clear()
        with self.assertRaisesRegex(ValueError, "ocr"):
            self.verify()

    def test_a_pinned_registry_version_cannot_select_two_provider_models(self):
        self.routes["conductor"] = "reader@1=writer"
        with self.assertRaisesRegex(ValueError, "conductor"):
            self.verify()
