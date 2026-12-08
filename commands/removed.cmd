# The change commands nodewise once had answer with the one line of script that does the same.

$ nodewise node add nodewise::x 'fn x() {}'
> `nodewise node add` is no command: every change is made through a script, all or nothing, with one verdict. As one line:
>   nodewise run -e 'nodewise.node_add("nodewise::x", "fn x() {}")'
> Many changes: one `nodewise run script.js` (`nodewise api` lists what a script can call).
exit 2

# Operations on many nodes take a list.
$ nodewise node remove a b
> `nodewise node remove` is no command: every change is made through a script, all or nothing, with one verdict. As one line:
>   nodewise run -e 'nodewise.node_remove(["a", "b"])'
> Many changes: one `nodewise run script.js` (`nodewise api` lists what a script can call).
exit 2

$ nodewise body set parse '{ 1 }'
> `nodewise body set` is no command: every change is made through a script, all or nothing, with one verdict. As one line:
>   nodewise run -e 'nodewise.body_set("parse", "{ 1 }")'
> Many changes: one `nodewise run script.js` (`nodewise api` lists what a script can call).
exit 2

$ nodewise contract trim f
> `nodewise contract trim` is no command: every change is made through a script, all or nothing, with one verdict. As one line:
>   nodewise run -e 'nodewise.contract_trim(["f"])'
> Many changes: one `nodewise run script.js` (`nodewise api` lists what a script can call).
exit 2

$ nodewise rename a b
> `nodewise rename` is no command: every change is made through a script, all or nothing, with one verdict. As one line:
>   nodewise run -e 'nodewise.rename("a", "b")'
> Many changes: one `nodewise run script.js` (`nodewise api` lists what a script can call).
exit 2

# eval: the code itself is the line.
$ nodewise eval 'nodewise.find("x")'
> `nodewise eval` is no command: every change is made through a script, all or nothing, with one verdict. As one line:
>   nodewise run -e 'nodewise.find("x")'
> Many changes: one `nodewise run script.js` (`nodewise api` lists what a script can call).
exit 2

# A flag's value is the option's, not one more argument.
$ nodewise crate dep a b --after c
> `nodewise crate dep` is no command: every change is made through a script, all or nothing, with one verdict. As one line:
>   nodewise run -e 'nodewise.crate_dep("a", "b", { after: "c" })'
> Many changes: one `nodewise run script.js` (`nodewise api` lists what a script can call).
exit 2

# A command given as one word (as a loop over commands does) is read as two.
$ nodewise "body set" f x
> `nodewise body set` is no command: every change is made through a script, all or nothing, with one verdict. As one line:
>   nodewise run -e 'nodewise.body_set("f", "x")'
> Many changes: one `nodewise run script.js` (`nodewise api` lists what a script can call).
exit 2

