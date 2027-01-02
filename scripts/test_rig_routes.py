import unittest

from rig_routes import check


class RouteTests(unittest.TestCase):
    def setUp(self):
        self.models = {"models": [{"slug": "vision"}, {"slug": "writer"}]}
        self.routes = {"ocr": "reader@1=vision", "judge": "reader@1=vision",
                       "skill": "author@2=writer"}

    def verify(self):
        check(self.models, self.routes)

    def test_each_route_needs_a_version_and_a_provider_model(self):
        self.verify()
        for value in ("reader=vision", "reader@=vision", "@1=vision", "reader@1="):
            with self.subTest(value=value):
                self.routes["ocr"] = value
                with self.assertRaisesRegex(ValueError, "ocr"):
                    self.verify()

    def test_unavailable_models_block_their_roles(self):
        self.models["models"].pop()
        with self.assertRaisesRegex(ValueError, "skill"):
            self.verify()
        self.models["models"].clear()
        with self.assertRaisesRegex(ValueError, "ocr"):
            self.verify()

    def test_a_pinned_registry_version_cannot_select_two_provider_models(self):
        self.routes["judge"] = "reader@1=writer"
        with self.assertRaisesRegex(ValueError, "judge"):
            self.verify()
