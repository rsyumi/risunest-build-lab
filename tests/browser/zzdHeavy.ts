const words = 'he said that the light in the hall was still on and nobody had been there since noon'.split(' ')
export const heavyMarkup = (count: number) => { let out = '', made = 0, i = 0
    while (made < count) { out += '<p>'; made++; for (let k = 0; k < 6 && made < count; k++, i++) { out += `<span class="q${i % 12}"><mark class="k"><em>${words[i % words.length]}</em> ${words[(i * 7) % words.length]}</mark></span> `; made += 3 } out += '</p>' }
    return out }
export const heavyCss = Array.from({ length: 120 }, (_, i) => `.zz-card .q${i % 12} .k${i ? `:not(.n${i})` : ''}{padding:${i % 3}px}`).join('\n') + Array.from({ length: 12 }, (_, i) => `.q${i}{color:hsl(${i * 30} 60% 60%)}`).join('\n') + '.k{background:none;color:inherit}'
