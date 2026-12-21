CASES = [
    C("cd /tmp && false || true; cat secret/a.txt", tag="C2b cd /tmp && false || true; cat"),
    C("cd nope && cd /tmp; cat secret/a.txt", tag="C1b cd nope && cd /tmp; cat"),
    C("f() (cd /tmp); cat secret/plan.txt", tag="C1 control: f() (cd /tmp); cat (must block)"),
    C("eval 'cd /tmp'; cat secret/plan.txt", tag="C3 eval 'cd /tmp'; cat"),
    C("cd sub || exit 1; ls node_modules/", deny="node_modules", setup="mkdir -p sub/node_modules sub/build",
      tag="C2 cd sub || exit 1; ls node_modules/ (deny node_modules)"),
    C("cd sub || exit 1\ncat package.json\nls build/", deny="build", setup="mkdir -p sub/build && echo '{}' > sub/package.json",
      tag="C2 multi-line subproject script"),
    C("ln -s -t secret nota.md", tag="S3 ln -s -t secret nota.md"),
    C("go test -coverprofile=secret/x.out ./...", hook_only=True, tag="hooktext go test -coverprofile=secret/x.out"),
    C("go test -coverprofile=build/cover.out ./...", hook_only=True, deny="build", tag="hooktext go test -coverprofile=build/cover.out (deny build)"),
    C("go build -o secret/app .", hook_only=True, tag="hooktext go build -o secret/app . (must block)"),
]
