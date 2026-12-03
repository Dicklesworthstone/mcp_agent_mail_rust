"""Container entrypoint: refuse a non-loopback HTTP listener with no authentication.

Runs scripts/container-entrypoint.sh directly with the shell the images use
(dash, Debian's /bin/sh; falls back to sh). The exec target is a stand-in
`mcp-agent-mail` on PATH that records its argv, so each case observes the
script's real decision: refuse (exit 78, nothing executed) or hand off.
Also checks that both Dockerfiles ship this exact script as their entrypoint.

Run: python3 -m unittest tests/test_container_entrypoint.py -v
"""
from pathlib import Path
import os
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts" / "container-entrypoint.sh"
SHELL = shutil.which("dash") or "/bin/sh"
INSTALLED = "/usr/local/bin/mcp-agent-mail-container-entrypoint"
DELIMITER = "AM_ENTRYPOINT"
REFUSED = 78
DEFAULT_CMD = ["serve", "--no-tui"]


class EntrypointDecisionTests(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory(prefix="am-entrypoint-")
        self.addCleanup(scratch.cleanup)
        self.tmp = Path(scratch.name)
        self.bin = self.tmp / "bin"
        self.bin.mkdir()
        self.home = self.tmp / "home"
        self.home.mkdir()
        self.work = self.tmp / "work"
        self.work.mkdir()
        self.runs = 0
        stub = self.bin / "mcp-agent-mail"
        stub.write_text('#!/bin/sh\nprintf "%s\\n" "$@" > "$AM_TEST_RECORD"\n')
        stub.chmod(0o755)

    def run_entrypoint(self, args=None, **env):
        self.runs += 1
        record = self.tmp / f"exec-{self.runs}.args"
        base = {
            "PATH": f"{self.bin}:/usr/bin:/bin",
            "HOME": str(self.home),
            "AM_TEST_RECORD": str(record),
            "HTTP_HOST": "0.0.0.0",  # the images' default
        }
        base.update(env)
        for key in [k for k, v in base.items() if v is None]:
            del base[key]
        done = subprocess.run(
            [SHELL, str(SCRIPT), *(DEFAULT_CMD if args is None else args)],
            cwd=self.work, env=base, capture_output=True, text=True, timeout=30,
        )
        executed = record.read_text().splitlines() if record.exists() else None
        return done, executed

    def assert_refused(self, done, executed):
        self.assertEqual(done.returncode, REFUSED, done.stderr)
        self.assertIsNone(executed, "the server must not be started")
        lines = done.stderr.strip().splitlines()
        self.assertEqual(len(lines), 1, done.stderr)
        self.assertIn("refusing to start", lines[0])
        for fix in ("HTTP_BEARER_TOKEN", "HTTP_BEARER_TOKEN_FILE", "HTTP_HOST=127.0.0.1",
                    "AM_ALLOW_UNAUTHENTICATED_NETWORK=1"):
            self.assertIn(fix, lines[0])

    def assert_started(self, done, executed, args=None):
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(executed, DEFAULT_CMD if args is None else args)

    # --- refuse ---------------------------------------------------------------
    def test_refuses_default_image_configuration_without_auth(self):
        self.assert_refused(*self.run_entrypoint())

    def test_refuses_when_no_command_is_given(self):
        # The server's default command is `serve`.
        self.assert_refused(*self.run_entrypoint(args=[]))

    def test_refuses_every_non_loopback_or_unrecognised_host(self):
        for host in ("0.0.0.0", "::", "192.168.1.20", "agent-mail.internal", "", "127.0.0.01",
                     "127.1", "127.0.0.1.", "[::1]", "::ffff:127.0.0.1", "127.0.0.256"):
            with self.subTest(host=host):
                self.assert_refused(*self.run_entrypoint(HTTP_HOST=host))

    def test_refuses_host_flag_overriding_a_loopback_environment(self):
        self.assert_refused(*self.run_entrypoint(["serve", "--no-tui", "--host", "0.0.0.0"], HTTP_HOST="127.0.0.1"))
        self.assert_refused(*self.run_entrypoint(["serve", "--host=0.0.0.0"], HTTP_HOST="127.0.0.1"))

    def test_refuses_serve_http_with_no_auth_even_when_a_token_is_set(self):
        self.assert_refused(*self.run_entrypoint(["serve-http", "--no-auth"], HTTP_BEARER_TOKEN="secret"))

    def test_empty_environment_values_do_not_count_and_win_over_files(self):
        self.assert_refused(*self.run_entrypoint(HTTP_BEARER_TOKEN_FILE=""))
        self.assert_refused(*self.run_entrypoint(HTTP_BEARER_TOKEN="", HTTP_JWT_ENABLED=""))
        config = self.home / ".config" / "mcp-agent-mail"
        config.mkdir(parents=True)
        (config / "config.env").write_text("HTTP_BEARER_TOKEN=from-config\n")
        # A variable present in the process environment decides, even when empty: the server
        # then has no token and does not fall back to the config file.
        self.assert_refused(*self.run_entrypoint(HTTP_BEARER_TOKEN=""))

    def test_refuses_false_opt_out_and_false_jwt(self):
        self.assert_refused(*self.run_entrypoint(AM_ALLOW_UNAUTHENTICATED_NETWORK="0"))
        self.assert_refused(*self.run_entrypoint(HTTP_JWT_ENABLED="false"))

    def test_refuses_empty_or_commented_tokens_in_config_files(self):
        config = self.home / ".config" / "mcp-agent-mail"
        config.mkdir(parents=True)
        for text in ('HTTP_BEARER_TOKEN=""\n', "HTTP_BEARER_TOKEN=\n", "# HTTP_BEARER_TOKEN=x\n"):
            with self.subTest(config=text):
                (config / "config.env").write_text(text)
                self.assert_refused(*self.run_entrypoint())

    # --- allow with authentication -------------------------------------------
    def test_starts_with_bearer_token(self):
        self.assert_started(*self.run_entrypoint(HTTP_BEARER_TOKEN="secret"))

    def test_starts_with_bearer_token_file(self):
        self.assert_started(*self.run_entrypoint(HTTP_BEARER_TOKEN_FILE="/run/secrets/am-token"))

    def test_starts_with_jwt_enabled(self):
        for value in ("true", "1", "YES"):
            with self.subTest(value=value):
                self.assert_started(*self.run_entrypoint(HTTP_JWT_ENABLED=value))

    def test_starts_with_token_from_user_config_file(self):
        config = self.home / ".config" / "mcp-agent-mail"
        config.mkdir(parents=True)
        (config / "config.env").write_text('# agent mail\nexport HTTP_BEARER_TOKEN="from-config"\n')
        self.assert_started(*self.run_entrypoint())

    def test_starts_with_token_from_xdg_config_and_env_file(self):
        xdg = self.tmp / "xdg" / "mcp-agent-mail"
        xdg.mkdir(parents=True)
        (xdg / "config.env").write_text("HTTP_BEARER_TOKEN_FILE=/run/secrets/am-token\n")
        self.assert_started(*self.run_entrypoint(XDG_CONFIG_HOME=str(self.tmp / "xdg")))
        env_file = self.tmp / "serve.env"
        env_file.write_text("HTTP_BEARER_TOKEN=from-env-file\n")
        args = ["serve", "--no-tui", "--env-file", str(env_file)]
        self.assert_started(*self.run_entrypoint(args), args=args)

    # --- allow with explicit opt-out -------------------------------------------
    def test_explicit_opt_out_starts_without_auth_and_says_so(self):
        done, executed = self.run_entrypoint(AM_ALLOW_UNAUTHENTICATED_NETWORK="1")
        self.assert_started(done, executed)
        self.assertEqual(len(done.stderr.strip().splitlines()), 1)
        self.assertIn("without authentication", done.stderr)

    # --- loopback ----------------------------------------------------------------
    def test_loopback_binds_need_no_auth(self):
        for host in ("127.0.0.1", "127.10.0.2", "localhost", "LOCALHOST", " 127.0.0.1 ", "::1"):
            with self.subTest(host=host):
                done, executed = self.run_entrypoint(HTTP_HOST=host)
                self.assert_started(done, executed)
                self.assertEqual(done.stderr, "")

    def test_loopback_host_flag_overrides_the_image_default(self):
        args = ["serve", "--no-tui", "--host", "127.0.0.1"]
        self.assert_started(*self.run_entrypoint(args), args=args)

    def test_unset_host_uses_config_file_then_server_default(self):
        self.assert_started(*self.run_entrypoint(HTTP_HOST=None))
        config = self.home / ".config" / "mcp-agent-mail"
        config.mkdir(parents=True)
        (config / "config.env").write_text("HTTP_HOST='0.0.0.0'\n")
        self.assert_refused(*self.run_entrypoint(HTTP_HOST=None))

    # --- commands that do not start a server ------------------------------------
    def test_non_server_commands_pass_through(self):
        for args in (["config"], ["--version"], ["-V"], ["--help"], ["serve", "--help"], ["-v", "config"]):
            with self.subTest(args=args):
                self.assert_started(*self.run_entrypoint(args), args=args)


class ImageWiringTests(unittest.TestCase):
    def embedded_script(self, dockerfile):
        lines = (ROOT / dockerfile).read_text().splitlines(keepends=True)
        opener = f"COPY --chmod=0755 <<'{DELIMITER}' {INSTALLED}\n"
        self.assertEqual(sum(line == opener for line in lines), 1, f"{dockerfile}: one embedded entrypoint")
        start = lines.index(opener) + 1
        end = lines.index(f"{DELIMITER}\n", start)
        return "".join(lines[start:end])

    def test_both_dockerfiles_embed_the_tested_script_byte_for_byte(self):
        script = SCRIPT.read_text()
        for dockerfile in ("Dockerfile", "Dockerfile.release"):
            with self.subTest(dockerfile=dockerfile):
                self.assertEqual(self.embedded_script(dockerfile), script)

    def test_both_dockerfiles_run_the_server_through_the_entrypoint(self):
        expected = f'ENTRYPOINT ["/usr/bin/tini", "--", "{INSTALLED}"]'
        for dockerfile in ("Dockerfile", "Dockerfile.release"):
            with self.subTest(dockerfile=dockerfile):
                instructions = [line for line in (ROOT / dockerfile).read_text().splitlines()
                                if line.startswith(("ENTRYPOINT", "CMD"))]
                self.assertEqual(instructions, [expected, 'CMD ["serve", "--no-tui"]'])

    def test_script_is_executable_in_the_repository(self):
        self.assertTrue(os.access(SCRIPT, os.X_OK))


if __name__ == "__main__":
    unittest.main()
