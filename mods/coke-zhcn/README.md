# coke-zhcn

Simplified Chinese text for Combat Mission. Prototype: it covers the main menu
of Final Blitzkrieg (Steam) and the briefings of its Courage Conquers,
Kampfgruppe Peiper and Knock 'em all Down! campaigns. Text without a
translation stays in English.

It needs a Coke host with API v9 and a profile with a `[text]` block. Copy
`coke_zhcn.dll` and `coke-zhcn.tsv` into the game's `coke\` folder and create an
empty `user_consent_coke_zhcn.txt` there. Delete that file to go back to English.

`coke-zhcn.tsv` is UTF-8 with one entry per line: the exact English text, a tab,
the Chinese text, and optionally a tab and `center`. For wrapped text, use the
whole paragraph as one entry; the Chinese is wrapped to the same column. A tab
at the start of a game line is drawn as four spaces, so write four spaces here.
Restart the game after editing it. The glyphs come from the Microsoft YaHei UI font in Windows.
