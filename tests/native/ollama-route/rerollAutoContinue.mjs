import assert from 'node:assert/strict'
import { createHash } from 'node:crypto'
import { readFileSync } from 'node:fs'
import { assertNoJsProcessing } from '../execution-profile/profile.mjs'

const { messages: rerollRows } = JSON.parse(readFileSync(new URL('../../fixtures/native-generation/ollama-reroll.json', import.meta.url), 'utf8'))
const carrierId = 'reroll-original'
const alternateText = 'Earlier alternative.'
const replies = ['New reply', ' goes on', ' and ends.']
const texts = replies.map((_, index) => replies.slice(0, index + 1).join(''))
const reservations = witness => witness.events.filter(event => event.command === 'native_generation_reserve_ollama')

export const rerollAutoContinueSettings = { autoContinueChat: true, autoContinueMinTokens: 0, notification: true }

export function rerollAutoContinueRows() {
    const index = rerollRows.findIndex(row => row.chatId === carrierId)
    // The TypeScript reference ends at the assistant and already has an alternate.
    const rows = structuredClone(rerollRows.slice(0, index + 1))
    const variants = rows[index].responseVariants
    const alternate = structuredClone(variants.candidates[0])
    alternate.id = 'reroll-earlier-alternate'
    alternate.messages[0].data = alternateText
    variants.candidates.push(alternate)
    return rows
}

export async function runRerollAutoContinueScenario({ name, driver, fixture, manifest, restart, until, verifyRestart, verifyTerminalWitness }) {
    const before = await driver.messages()
    assert.deepEqual(before, rerollAutoContinueRows(), 'The real Reroll starts with two stored candidates')
    const original = before.at(-1)
    const index = before.length - 1
    const history = before.slice(0, index)
    const reset = history.findIndex(row => row.disabled === 'allBefore')
    assert.ok(reset > 0 && index > 8, 'Reroll exercises the bounded window at a nonzero absolute offset')

    const rounds = []
    fixture.hold()
    await driver.begin({ captureNotifications: true })
    await driver.reroll(carrierId)
    for (const [round, reply] of replies.entries()) {
        await fixture.waitForRequests(round + 1)
        assert.equal(fixture.heldCount, 1)
        const request = fixture.requests[round]
        assert.deepEqual([request.method, request.url, request.json.stream], ['POST', '/api/chat', false])
        if (!round) {
            assert.deepEqual(request.json.messages.filter(message => message.role !== 'system'), history.slice(reset + 1)
                .map(({ role, data }) => ({ role: role === 'char' ? 'assistant' : role, content: data })))
        }
        const witness = await until(() => driver.witness(), value => reservations(value)[round]?.result?.ticket,
            `native Reroll round ${round + 1} reservation`)
        assert.deepEqual(witness.generationEnds, [], 'Reroll remains active between rounds')
        assert.deepEqual(witness.notifications, [], 'Partial rounds do not notify')
        const reservation = reservations(witness)[round]
        assert.equal(reservation.intentKind, round ? 'continue' : 'ordinary')
        assert.ok(reservation.historyWindowMultiplier > 0)
        const ticket = reservation.result.ticket
        const issued = await until(() => driver.status(ticket), status => status.dispatch === 'issued', 'native Reroll round dispatch')
        assert.deepEqual([issued.phase, issued.output], ['running', 'none'])

        const chat = await driver.conversation()
        const recovery = chat.rerollRecovery
        assert.deepEqual([recovery.phase, recovery.startIndex, recovery.anchorId], ['generating', index, history.at(-1).chatId])
        assert.deepEqual(recovery.original, [original], 'Both original variants survive while the request is held')
        assert.deepEqual(chat.message.slice(0, index), history)
        if (round) {
            const previous = rounds[round - 1]
            const output = chat.message[index]
            assert.equal(chat.message.length, before.length, 'Continuation reuses the same absolute row')
            assert.deepEqual([output.chatId, output.data, issued.continuedMessageId],
                [previous.messageId, texts[round - 1], previous.messageId], 'Continue targets the preceding committed reply')
            assert.deepEqual(reservation.autoContinue.parentTicket, previous.ticket)
            assert.deepEqual(recovery.firstOutput, { id: output.chatId, offset: 0 })
            assert.deepEqual(recovery.outputs, { [output.chatId]: output }, 'Recovery tracks the current output identity only')
        } else {
            assert.deepEqual(chat.message, history, 'No output is stored before the first provider reply')
            assert.deepEqual(recovery.outputs, {})
        }
        rounds.push({ ticket, messageId: issued.messageId })
        fixture.setReply({ content: reply })
        fixture.release()
        if (round + 1 < replies.length) fixture.hold()
    }

    await driver.idle()
    const witness = await until(() => driver.witness(), value => value.generationEnds.length > 0, 'one completed Reroll chain')
    const chat = await driver.conversation()
    assert.equal(chat.rerollRecovery == null, true)
    assert.equal(chat.message.length, before.length, 'Reroll replaces one row without appending another')
    assert.deepEqual(chat.message.slice(0, index), history)
    const carrier = chat.message[index]
    assert.deepEqual([carrier.chatId, carrier.data], [carrierId, texts.at(-1)])
    const variants = carrier.responseVariants
    assert.equal(variants.groupId, carrierId)
    assert.equal(variants.candidates.length, 3)
    assert.deepEqual(variants.candidates.slice(0, 2), original.responseVariants.candidates)
    const latest = variants.candidates[2]
    const finalRound = rounds.at(-1)
    assert.equal(variants.selectedId, latest.id)
    assert.equal(latest.messages.length, 1)
    assert.deepEqual([latest.messages[0].role, latest.messages[0].chatId, latest.messages[0].data],
        ['char', finalRound.messageId, texts.at(-1)])
    await driver.shown(carrierId, texts.at(-1), { exactBody: true })
    await driver.candidatePage(carrierId, '3/3')

    assert.equal(reservations(witness).length, replies.length)
    const executes = witness.events.filter(event => event.command === 'native_generation_execute')
    assert.deepEqual(executes.map(event => [event.state, event.result?.ticket]), rounds.map(round => ['resolved', round.ticket]))
    const messageIds = rounds.map(round => round.messageId)
    assert.equal(new Set(messageIds).size, replies.length)
    assert.deepEqual(witness.generationEnds, [{ characterId: 'character', conversationId: 'conversation', reroll: true,
        status: 'completed', messageIds }])
    assert.deepEqual(witness.notifications, [{ body: texts.at(-1) }])
    const proofs = rounds.map(({ ticket, messageId }, round) => {
        verifyTerminalWitness(witness, ticket, 'completed', { requireStatus: false })
        const proof = witness.events.find(event => event.command === 'native_generation_proof' && event.result?.at === 'completed'
            && event.result.ticket.epoch === ticket.epoch && event.result.ticket.sequence === ticket.sequence).result
        assert.equal(proof.outputMessageId, messageId)
        assert.equal(proof.receipts.output.outputHash, createHash('sha256').update(texts[round]).digest('hex'))
        assert.ok(proof.affectedUnitKeys.includes(JSON.stringify(['conversation', 'character', 'conversation', 'rerollRecovery'])))
        return proof
    })
    const snapshot = await driver.profile(true)
    assertNoJsProcessing(snapshot, manifest)
    assert.equal(witness.conversationReads.complete, 0, 'Reroll stays in its bounded window')
    assert.equal(fixture.requestCount, replies.length)

    const current = await restart(driver)
    const restartEvidence = await verifyRestart(current, manifest, snapshot, async reopened => {
        assert.deepEqual(await reopened.messages(), chat.message)
        assert.equal((await reopened.conversation()).rerollRecovery == null, true)
        await reopened.shown(carrierId, texts.at(-1), { exactBody: true })
        const proof = await reopened.invoke('native_generation_proof', { ticket: finalRound.ticket, normalization: null })
        assert.deepEqual(proof.receipts.output, proofs.at(-1).receipts.output)
    })
    assert.deepEqual(restartEvidence.witness.notifications, [])
    assert.deepEqual(restartEvidence.witness.generationEnds, [])
    await current.candidatePage(carrierId, '3/3')
    const candidateTexts = [original.data, alternateText, texts.at(-1)]
    for (const [direction, candidate] of [[-1, 1], [-1, 0], [1, 1], [1, 2]]) {
        await current.selectCandidate(carrierId, direction)
        const selected = await until(() => current.conversation(), value => value.message[index]?.responseVariants?.selectedId
            === variants.candidates[candidate].id, 'Reroll candidate selection is durable')
        assert.equal(selected.message.length, before.length)
        assert.deepEqual(selected.message.slice(0, index), history)
        assert.equal(selected.message[index].data, candidateTexts[candidate])
        await current.shown(carrierId, candidateTexts[candidate], { exactBody: true })
        await current.candidatePage(carrierId, `${candidate + 1}/3`)
        assert.equal(fixture.requestCount, replies.length, 'Restart and selecting a stored response issue no POST')
    }
    return { name, passed: true, requests: fixture.requestCount, rounds, proofs, rows: chat.message, witness,
        snapshot, restartEvidence, restartVerified: true }
}
