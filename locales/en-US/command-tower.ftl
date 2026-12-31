command-tower-summary = Read the pack's Spiral Abyss tables again on every game server of the region.
command-tower-reloaded = Reloaded { $rows ->
        [one] { $rows } tower schedule row
       *[other] { $rows } tower schedule rows
    } on { $games ->
        [one] { $games } game server
       *[other] { $games } game servers
    }.
command-tower-reload-failed = { $reloaded } of { $games } game servers confirmed the tower reload. The server log names the others and the reason.
