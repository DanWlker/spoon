# Command Line Options

## -C, --repo \<PATH\>

Open a repository from the specified directory. Defaults to the current directory.

## -n, --max-count \<NUMBER\>

Maximum number of commits to render.

If not specified, all commits will be rendered.
It behaves similarly to the `--max-count` option of `git log`.

## -p, --protocol \<TYPE\>

A protocol type for rendering images of commit graphs.

_Possible values:_ `auto`, `iterm`, `kitty`, `kitty-unicode`

By default `auto` will guess the best supported protocol for the current terminal (if listed in [Supported terminal emulators](./compatibility.md#supported-terminal-emulators)).

## -o, --order \<TYPE\>

Commit ordering algorithm.

_Possible values:_ `chrono`, `topo`

`chrono` will order commits by commit date if possible.

<img src="https://raw.githubusercontent.com/DanWlker/spoon/spoon/img/order-chrono.png" width=300>

`topo` will order commits on the same branch consecutively if possible.

<img src="https://raw.githubusercontent.com/DanWlker/spoon/spoon/img/order-topo.png" width=300>

## -g, --graph-width \<TYPE\>

The character width that a graph image unit cell occupies.

_Possible values:_ `auto`, `double`, `single`

If not specified or `auto` is specified, `double` will be used automatically if the commits panel, beside the refs sidebar, is wide enough to display it, `single` otherwise. `double` asked for only needs the terminal to be wide enough; beside the sidebar the graph may then be cut on the right.

The width is picked when the app starts and kept until it quits: a graph grown wider by a reload, or a terminal made narrower, cuts the graph off on the right.

<img src="https://raw.githubusercontent.com/DanWlker/spoon/spoon/img/graph-width-double.png" width=300>

<img src="https://raw.githubusercontent.com/DanWlker/spoon/spoon/img/graph-width-single.png" width=300>

## -s, --graph-style \<TYPE\>

The commit graph image edge style. By default, `curved`.

_Possible values:_ `rounded`, `angular`, `curved`

`rounded` will use rounded edges for the graph lines.

<img src="https://raw.githubusercontent.com/DanWlker/spoon/spoon/img/style-rounded.png" width=400>

`angular` will use angular edges for the graph lines.

<img src="https://raw.githubusercontent.com/DanWlker/spoon/spoon/img/style-angular.png" width=400>

`curved` will use curved edges for the graph lines.

<img src="https://raw.githubusercontent.com/DanWlker/spoon/spoon/img/style-curved.png" width=400>
    
## --graph-antialias, --no-graph-antialias

`--graph-antialias` enables antialiasing for graph lines and commit circles, as by default, even when disabled in the config file.

`--no-graph-antialias` disables antialiasing.

These flags cannot be used together.

## -i, --initial-selection \<TYPE\>

The initial selection of commit when starting the application.

_Possible values:_ `latest`, `head`

`latest` will select the latest commit.

`head` will select the commit at HEAD.

## -b, --primary-branch \<BRANCH\>

The primary branch to keep on the leftmost column.

When specified, Spoon preserves the first-parent commit spine of the specified branch along the leftmost column, displaying other branches in subsequent columns even if they contain newer commits.

## --local-changes

Start on the local changes page instead of the commit graph.

## -h, --help

Print the options.

## -V, --version

Print the version.
