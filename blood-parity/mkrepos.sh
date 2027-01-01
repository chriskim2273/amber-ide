set -e
cd "$1"
g() { git -c user.email=t@example.invalid -c user.name=t -c init.defaultBranch=main -c protocol.file.allow=always "$@"; }
g init -q plain && (cd plain && echo a > a && g add a && g commit -qm a)
mkdir -p plain/deep/er
g -C plain worktree add -q ../linked -b feat/side
mkdir linked/sub
g clone -q plain detached && g -C detached checkout -q --detach
g -C plain worktree add -q --detach ../linked-detached
g init -q unborn
g init -q "sp ace é" && g -C "sp ace é" checkout -q -b 'ünï/☃'
g init -q super && (cd super && g submodule --quiet add ../plain mod && g commit -qm s)
g clone -q plain packed && g -C packed pack-refs --all
g init -q --bare bare.git
g -C plain worktree add -q --relative-paths ../relative -b rel 2>/dev/null || true
mkdir viasym && ln -s ../plain/.git viasym/.git
ln -s plain symrepo
mkdir outside broken && echo 'not a pointer' > broken/.git
mkdir dangling && echo 'gitdir: /nonexistent/x' > dangling/.git
mkdir -p plain/nested-broken && echo 'nonsense' > plain/nested-broken/.git
mkdir noread && echo 'gitdir:   ../plain/.git   ' > noread/.git
mkdir uni && printf 'gitdir:\xc2\xa0../plain/.git\xe2\x80\x83\n' > uni/.git
mkdir badutf && printf 'gitdir: \xff\n' > badutf/.git
