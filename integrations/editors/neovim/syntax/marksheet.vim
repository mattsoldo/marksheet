if exists("b:current_syntax")
  finish
endif

syntax match marksheetHeader /\%1l^#!marksheet \d\+\.\d\+$/
syntax match marksheetComment /^\%(\%1l#!marksheet \d\+\.\d\+$\)\@!#.*$/ contains=marksheetTodo
syntax keyword marksheetTodo TODO FIXME NOTE contained
syntax match marksheetDirective /^\s*@\%(book\|sheet\|block\|table\|end\|name\|style\|apply\|column\|row\|fill\|use\|require\|extension\)\>/
syntax match marksheetBoolean /\<\%(true\|false\)\>/
syntax match marksheetNumber /\%(^\|[^[:alnum:]_.]\)\zs-\=\%(0\|[1-9]\d*\)\%(\.\d\+\)\?\%([eE][+-]\?\d\+\)\?\ze\%($\|[^[:alnum:]_.]\)/
syntax match marksheetCell /\<[A-Z]\+[1-9]\d*\>/
syntax match marksheetDelimiter /[│|]/
syntax region marksheetString start=/"/ skip=/""\|\\./ end=/"/

highlight default link marksheetHeader PreProc
highlight default link marksheetComment Comment
highlight default link marksheetTodo Todo
highlight default link marksheetDirective Keyword
highlight default link marksheetBoolean Boolean
highlight default link marksheetNumber Number
highlight default link marksheetCell Identifier
highlight default link marksheetDelimiter Delimiter
highlight default link marksheetString String

let b:current_syntax = "marksheet"
