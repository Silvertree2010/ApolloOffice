"""Check generated Docker fixture programs without requiring Docker or network."""
import ast
import json
import unittest

from worker_build_failure_acceptance import FNM_URL, fault_dockerfile, production_fragments


class WorkerBuildFixtureTests(unittest.TestCase):
    def test_all_generated_programs_compile_and_keep_literals(self):
        fragment, _ = production_fragments()
        # Verify the inputs and marker survive serialization even when an
        # input contains text resembling another input name.
        fragment += '\n# URL STATUSES FRAGMENT __FIXTURE_VALID_ARCHIVE__'
        for statuses, valid in (([404], False), ([200], False),
                                ([618, 618], False), ([618, 200], False),
                                ([618, 200], True)):
            with self.subTest(statuses=statuses, valid=valid):
                dockerfile = fault_dockerfile('fixture-image', fragment, statuses, valid)
                command = json.loads(dockerfile.split('\nRUN ', 1)[1])
                self.assertEqual(command[:2], ['python3', '-c'])
                program = command[2]
                tree = ast.parse(program)
                compile(tree, '<test Docker fixture>', 'exec')
                bindings = {
                    node.targets[0].id: ast.literal_eval(node.value)
                    for node in tree.body[:4]
                }
                self.assertEqual(bindings, {
                    'STATUSES': statuses,
                    '__FIXTURE_VALID_ARCHIVE__': valid,
                    'FRAGMENT': fragment,
                    'URL': FNM_URL,
                })
                self.assertIn('APOLLO_FNM_FIXTURE_FRESH_URL',
                              [node.value for node in ast.walk(tree)
                               if isinstance(node, ast.Constant)])


if __name__ == '__main__':
    unittest.main()
