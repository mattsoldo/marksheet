#!marksheet 0.1
@use recovery@1
@sheet first "First"
@block A1 csv
first
@end
@sheet broken Broken
@block B1 csv
ignored
@end
@extension recovery@1 "broken"
payload
@end
@block B1
@sheet ghost "Ghost"
2023-99-99
@end
@extension recovery@1
@sheet phantom "Phantom"
@end
@fill B1 =1
@apply B1 ignored
@column B width=4
@row 2 height=4
@book locale="en-US"
@style ignored bold=true
@name ignored = first!A1
@use ignored@1
@require required@1
@sheet first "Duplicate"
@block C1 csv
ignored
@end
@extension recovery@1 "duplicate"
payload
@end
@sheet first "Duplicate Again"
@sheet final "Final"
@block D1 csv
final
@end
@extension recovery@1 "final"
payload
@end
