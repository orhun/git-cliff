---
sidebar_position: 4
---

# Configuration

**git-cliff** configuration file supports [TOML](https://github.com/toml-lang/toml) (preferred) and [YAML](https://yaml.org) formats.

## File Path

When the `--config` option is **not** given, **git-cliff** automatically discovers the configuration file, first in the project directory and then in the global user directory. If no configuration file is found, **git-cliff** will use the default configuration values. See [cliff.toml](https://github.com/orhun/git-cliff/blob/main/config/cliff.toml) for the default configuration values.

Discovery starts from the directory given by `--workdir` when that option is used, and from the current directory otherwise.

:::tip

The configuration schema is published on [SchemaStore](https://www.schemastore.org/git-cliff.json).

:::

It looks for the following project configuration files in this order:

- `cliff.toml`
- `.cliff.toml`
- `.config/cliff.toml`

If no configuration file is found in the current directory, it will search the parent directories.

### Global Configuration

The global configuration file is located at:

```text
<CONFIG_DIR>/git-cliff/cliff.toml
```

`<CONFIG_DIR>` is the `config_dir()` returned by [`etcetera`](https://github.com/lunacookies/etcetera)'s default base strategy and depends on the platform:

- Linux: `$XDG_CONFIG_HOME`, or `~/.config`
- macOS: `$XDG_CONFIG_HOME`, or `~/.config`
- Windows: `%APPDATA%` (typically `~\AppData\Roaming`)

On macOS, the legacy `~/Library/Application Support/git-cliff/cliff.toml` path is also supported for backwards compatibility.

## Named Changelog Styles

Use `--style <NAME>` when you publish changelogs in different formats from the same Git history. Define the default output in `[changelog]` and add a table for each named style.

```toml
[changelog]
header = "# Changelog\n"
output = "CHANGELOG.md"

[changelog.text]
header = "Release notes\n"
body = """
{% for commit in commits %}- {{ commit.message }}
{% endfor %}
"""
output = "release-notes.txt"
```

```sh
git-cliff
git-cliff --style text
```

Each invocation renders one style. A named style inherits omitted fields from `[changelog]` and uses the same Git settings. Style names are case sensitive. An unknown name causes the command to fail. Environment overrides and command-line options such as `--body` and `--output` take precedence over the selected style.

## Environment Configuration Overrides

It's possible to use environment variables to override configuration elements. If an environment variable matches a configuration element, the variable's value will be used instead of the element's.

Format:

```
[PREFIX]__[CONFIG SECTION]__[FIELD NAME]
```

### Examples

To override the `footer` element:

```bash
export GIT_CLIFF__CHANGELOG__FOOTER="<!-- footer from env -->"
```

To override the `ignore_tags` element:

```bash
export GIT_CLIFF__GIT__IGNORE_TAGS="v[0-9]+.[0-9]+.[0-9]+-rc[0-9]+"
```
