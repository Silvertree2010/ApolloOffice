# Diagnóstico — timeout intermitente do shell no Windows

## Evidência

- Main após #229: run 46103976964, job Windows 140852474908, falha em `src/sh.rs:1687`, watchdog de 5 s; rerun do mesmo SHA aprovado.
- #239: [run 46161297026](https://github.com/croquete1/ApolloOffice/actions/runs/46161297026), job Windows 141028980329, mesma asserção, 462 aprovados, 1 falhado, 1 ignorado. Ubuntu e pós-merge #238 aprovados. Repetição do job falhado solicitada sem mudar SHA.
- O script de 200 kB anterior passou; a falha está na segunda chamada, com timeout aninhado de 3 s e watchdog de 5 s. Não prova que seja causado por carga, MSYS, pipe EOF, coreutils ou startup. O watchdog atual devolve mensagem genérica e descarta stdout parcial.

## Diagnóstico proposto

Manter ambos os limites e o gate obrigatório. No teste existente, observar três marcadores fixos com tempos monotónicos pelo callback de streaming já utilizado por hxl: entrada do shell interno, execução do comando filho e regresso do timeout aninhado. Preservar exit status do comando e verificar stdout completo e a sequência observada. Não registar ambiente, argumentos reais de utilizadores ou segredos. Não mudar implementação de produção, política de watchdog, plataforma ou seleção dos testes.

Interpretação de futuras falhas: sem marcadores, execução não observada antes da entrada (inclui atraso de leitura); só entrada, não observada conclusão do filho; entrada e filho, regresso do timeout não observado; todos os marcadores, investigar saída/EOF/wait. Marcadores são recebidos por stdout, não timestamps precisos do processo filho. CI verde não comprova causa nem elimina intermitência.

Rust local indisponível; manter draft até CI oficial. Sem revisão independente CodeRabbit.

## Atualização

A repetição do job Windows de #239 (141031278392) no mesmo HEAD passou. CI inicial #240 46162119141 também verde em Ubuntu e Windows. Isto não reproduz a falha nem prova estabilidade; nenhuma alteração dos limites. #239 integrada, sincronizar #240 e validar de novo.

## Recorrência na #311 (29/11/2026)

[CI 46320106470, job Windows 141525996738](https://github.com/croquete1/ApolloOffice/actions/runs/46320106470/job/141525996738): timeout exterior 5 s, elapsed_ms=5176, apenas marcador nested-enter observado aos 4926 ms. O primeiro marcador chegou quase no fim do orçamento; isso não demonstra se o atraso ocorreu no arranque, probes, escalonamento ou entrega de stdout. O job Windows repetido 141528084224 passou no mesmo HEAD; Ubuntu passou na primeira tentativa. Não alterar timeout ou suprimir teste. Próximo diagnóstico: medir separadamente arranque do wrapper, deteção de GNU timeout e entrada do shell interior numa reprodução Windows; correlacionar com carga e evitar registar scripts ou ambiente. Não considerar resolvido apenas por rerun.
